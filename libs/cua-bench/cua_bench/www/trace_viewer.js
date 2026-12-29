(function () {
  const overlay = document.getElementById('overlay');
  const overlayImg = document.getElementById('overlayImg');
  const progressWrap = document.getElementById('progressWrap');
  let current = { row: -1, img: -1 };

  // Trace content is untrusted. It arrives as JSON data blocks and may reach the
  // page only as text nodes, never as markup.
  const TRACE = JSON.parse(document.getElementById('trace-data').textContent);
  const ROWS = Array.from(document.querySelectorAll('script.trace-row'), (el) =>
    JSON.parse(el.textContent)
  );
  const ROW_META = ROWS.map((row) => row.meta);
  const bounds = new Map();

  function element(tag, className, text) {
    const el = document.createElement(tag);
    if (className) el.className = className;
    if (text !== undefined) el.textContent = text;
    return el;
  }

  function appendLabel(parent, key, type) {
    if (key !== null) {
      parent.append(element('span', 'json-key', JSON.stringify(key)), ': ');
    }
    parent.append(element('span', 'json-type', type), ' ');
  }

  // Renders one JSON value; containers up to `openDepth` levels deep start open.
  // Children are built on first open, so large collapsed values cost nothing.
  function jsonNode(key, value, openDepth) {
    if (value === null || typeof value !== 'object') {
      const type = value === null ? 'null' : typeof value;
      const line = element('div');
      appendLabel(line, key, type);
      line.append(element('span', 'json-value json-' + type, JSON.stringify(value)));
      return line;
    }
    const isArray = Array.isArray(value);
    const entries = isArray ? value.map((item, i) => [i, item]) : Object.entries(value);
    const details = element('details');
    const summary = element('summary');
    appendLabel(summary, key, isArray ? 'array' : 'object');
    summary.append(
      isArray ? '[ ' : '{ ',
      element('span', 'json-size', entries.length + (entries.length === 1 ? ' item' : ' items')),
      isArray ? ' ]' : ' }'
    );
    const children = element('div', 'json-children');
    details.append(summary, children);
    let built = false;
    const build = () => {
      if (built) return;
      built = true;
      children.append(...entries.map(([k, v]) => jsonNode(k, v, openDepth - 1)));
    };
    if (openDepth > 0) {
      details.open = true;
      build();
    }
    details.addEventListener('toggle', () => {
      if (details.open) build();
    });
    return details;
  }

  function jsonView(value) {
    const root = element('div', 'json');
    const copy = element('button', 'json-copy', 'copy');
    copy.type = 'button';
    copy.addEventListener('click', async () => {
      const text = typeof value === 'string' ? value : JSON.stringify(value, null, 2);
      try {
        await navigator.clipboard.writeText(text);
        copy.textContent = 'copied';
      } catch (e) {
        copy.textContent = 'copy failed';
      }
      setTimeout(() => (copy.textContent = 'copy'), 1500);
    });
    root.append(copy, jsonNode(null, value, 3));
    return root;
  }

  function renderRow(row, rowIdx) {
    const tr = element('tr');
    const images = element('td');
    row.images.forEach((src, imgIdx) => {
      const container = element('div', 'img-container');
      const img = element('img', 'trace-img');
      img.dataset.row = rowIdx;
      img.dataset.img = imgIdx;
      img.src = src;
      container.append(img);
      if (imgIdx > 0) images.append(element('br'));
      images.append(container);
    });
    const cells = [row.meta, row.data].map((value) => {
      const td = element('td');
      td.append(jsonView(value));
      return td;
    });
    tr.append(...cells, images);
    return tr;
  }

  document.title = 'Trace Viewer - ' + TRACE.name;
  document.getElementById('title').textContent = 'Trace Viewer - ' + TRACE.path;
  document.getElementById('rows').append(...ROWS.map(renderRow));

  // Collision detection for label positioning
  function checkCollision(rect1, rect2) {
    return !(
      rect1.right < rect2.left ||
      rect1.left > rect2.right ||
      rect1.bottom < rect2.top ||
      rect1.top > rect2.bottom
    );
  }

  function findBestLabelPosition(bboxRect, labelWidth, labelHeight, existingRects, scaleX, scaleY) {
    const positions = [
      { class: 'pos-top', x: bboxRect.x, y: bboxRect.y - labelHeight },
      { class: 'pos-bottom', x: bboxRect.x, y: bboxRect.y + bboxRect.height },
      { class: 'pos-right', x: bboxRect.x + bboxRect.width, y: bboxRect.y },
      { class: 'pos-left', x: bboxRect.x - labelWidth, y: bboxRect.y },
    ];

    for (const pos of positions) {
      const labelRect = {
        left: pos.x * scaleX,
        top: pos.y * scaleY,
        right: (pos.x + labelWidth) * scaleX,
        bottom: (pos.y + labelHeight) * scaleY,
      };

      let hasCollision = false;
      for (const existingRect of existingRects) {
        if (checkCollision(labelRect, existingRect)) {
          hasCollision = true;
          break;
        }
      }

      if (!hasCollision) {
        return { position: pos, rect: labelRect };
      }
    }

    // If all positions collide, use top position as fallback
    const fallbackPos = positions[0];
    const fallbackRect = {
      left: fallbackPos.x * scaleX,
      top: fallbackPos.y * scaleY,
      right: (fallbackPos.x + labelWidth) * scaleX,
      bottom: (fallbackPos.y + labelHeight) * scaleY,
    };
    return { position: fallbackPos, rect: fallbackRect };
  }

  // Parse HTML to extract bounding box data
  function parseBboxData(htmlString) {
    if (!htmlString) return [];

    const parser = new DOMParser();
    const doc = parser.parseFromString(htmlString, 'text/html');
    const elements = [];

    // Find all elements with data-bbox attributes
    const rootEl = doc.querySelector('html');
    const bboxElements = rootEl.querySelectorAll(
      '[data-bbox-x][data-bbox-y][data-bbox-width][data-bbox-height]'
    );

    bboxElements.forEach((el) => {
      // Only include leaf elements (no child elements) that have aria-label
      const hasAriaLabel = el.hasAttribute('aria-label');
      const hasChildElements = el.children.length > 0;

      if (!hasAriaLabel || hasChildElements) {
        return; // Skip this element
      }

      const x = parseInt(el.getAttribute('data-bbox-x') || '0');
      const y = parseInt(el.getAttribute('data-bbox-y') || '0');
      const width = parseInt(el.getAttribute('data-bbox-width') || '0');
      const height = parseInt(el.getAttribute('data-bbox-height') || '0');

      // Get window screen offset
      let screenX = parseInt(rootEl.getAttribute('data-window-screen-x') || '0');
      let screenY = parseInt(rootEl.getAttribute('data-window-screen-y') || '0');

      // Create label from aria-label and element info
      let label = el.getAttribute('aria-label') || '';
      // label += ` (${el.tagName.toLowerCase()}`;
      // if (el.id) label += `#${el.id}`;
      // if (el.className) label += `.${el.className.split(' ')[0]}`;
      // label += ')';

      elements.push({
        x: x + screenX,
        y: y + screenY,
        width,
        height,
        label,
        element: el,
      });
    });

    return elements;
  }

  // Every labelled box in a row's window snapshots; null for a row without a snapshot.
  function rowBboxes(row) {
    const windows = ROWS[row].data?.snapshot?.windows;
    if (!Array.isArray(windows)) return null;
    return windows.flatMap((window) => parseBboxData(window?.html));
  }

  // Create overlay elements for an image
  function createOverlays(imgElement, bboxData) {
    let container = imgElement.parentElement;
    if (!container || !container.classList.contains('img-container')) {
      // Wrap image in container if not already wrapped
      const wrapper = document.createElement('div');
      wrapper.className = 'img-container';
      imgElement.parentNode.insertBefore(wrapper, imgElement);
      wrapper.appendChild(imgElement);
      container = wrapper;
    }

    // Remove existing overlays
    container.querySelectorAll('.bbox-overlay, .bbox-label').forEach((el) => el.remove());

    const checkbox = document.getElementById('overlaySnapshotCheckbox');
    if (!checkbox || !checkbox.checked) {
      return;
    }

    // Check if image has loaded and has dimensions
    if (
      !imgElement.naturalWidth ||
      !imgElement.naturalHeight ||
      !imgElement.clientWidth ||
      !imgElement.clientHeight
    ) {
      return;
    }

    // Calculate scale factors
    const scaleX = imgElement.clientWidth / imgElement.naturalWidth;
    const scaleY = imgElement.clientHeight / imgElement.naturalHeight;

    // Initialize existingRects with element bounding boxes to avoid placing labels on elements
    const existingRects = bboxData.map((bbox) => ({
      left: bbox.x * scaleX + 4,
      top: bbox.y * scaleY + 4,
      right: (bbox.x + bbox.width) * scaleX - 4,
      bottom: (bbox.y + bbox.height) * scaleY - 4,
    }));

    bboxData.forEach((bbox) => {
      // Create overlay rectangle
      const overlay = document.createElement('div');
      overlay.className = 'bbox-overlay';
      overlay.style.left = bbox.x * scaleX + 'px';
      overlay.style.top = bbox.y * scaleY + 'px';
      overlay.style.width = bbox.width * scaleX + 'px';
      overlay.style.height = bbox.height * scaleY + 'px';

      // Create label with collision detection
      const label = document.createElement('div');
      label.className = 'bbox-label';
      label.textContent = bbox.label;

      // Estimate label dimensions (approximate)
      const labelWidth = bbox.label.length * 6 + 8; // rough estimate
      const labelHeight = 16;

      // Find best position for label
      const result = findBestLabelPosition(
        bbox,
        labelWidth,
        labelHeight,
        existingRects,
        scaleX,
        scaleY
      );

      label.style.left = result.position.x * scaleX + 'px';
      label.style.top = result.position.y * scaleY + 'px';
      label.classList.add(result.position.class);

      // Track this label's bounding box
      existingRects.push(result.rect);

      container.appendChild(overlay);
      container.appendChild(label);
    });
  }

  // Create overlays for full-screen preview
  function createFullScreenOverlays(imgElement, bboxData) {
    const container = document.getElementById('overlayImgContainer');

    // Remove existing overlays
    container.querySelectorAll('.overlay-bbox, .overlay-label').forEach((el) => el.remove());

    const checkbox = document.getElementById('overlaySnapshotCheckboxFullscreen');
    if (!checkbox || !checkbox.checked) {
      return;
    }

    // Check if image has loaded and has dimensions
    if (
      !imgElement.naturalWidth ||
      !imgElement.naturalHeight ||
      !imgElement.clientWidth ||
      !imgElement.clientHeight
    ) {
      return;
    }

    // Calculate scale factors
    const scaleX = imgElement.clientWidth / imgElement.naturalWidth;
    const scaleY = imgElement.clientHeight / imgElement.naturalHeight;

    // Initialize existingRects with element bounding boxes to avoid placing labels on elements
    const existingRects = bboxData.map((bbox) => ({
      left: bbox.x * scaleX + 4,
      top: bbox.y * scaleY + 4,
      right: (bbox.x + bbox.width) * scaleX - 4,
      bottom: (bbox.y + bbox.height) * scaleY - 4,
    }));

    bboxData.forEach((bbox) => {
      // Create overlay rectangle
      const overlay = document.createElement('div');
      overlay.className = 'overlay-bbox';
      overlay.style.left = bbox.x * scaleX + 'px';
      overlay.style.top = bbox.y * scaleY + 'px';
      overlay.style.width = bbox.width * scaleX + 'px';
      overlay.style.height = bbox.height * scaleY + 'px';

      // Create label with collision detection
      const label = document.createElement('div');
      label.className = 'overlay-label';
      label.textContent = bbox.label;

      // Estimate label dimensions (approximate, larger for full-screen)
      const labelWidth = bbox.label.length * 8 + 12; // rough estimate
      const labelHeight = 20;

      // Find best position for label
      const result = findBestLabelPosition(
        bbox,
        labelWidth,
        labelHeight,
        existingRects,
        scaleX,
        scaleY
      );

      label.style.left = result.position.x * scaleX + 'px';
      label.style.top = result.position.y * scaleY + 'px';
      label.classList.add(result.position.class);

      // Track this label's bounding box
      existingRects.push(result.rect);

      container.appendChild(overlay);
      container.appendChild(label);
    });
  }

  // Update overlays for all images
  function updateAllOverlays() {
    document.querySelectorAll('.trace-img').forEach((img) => {
      const row = parseInt(img.getAttribute('data-row'));
      const allBboxData = rowBboxes(row);

      if (allBboxData) {
        if (img.complete && img.naturalWidth > 0) {
          createOverlays(img, allBboxData);
        } else {
          img.onload = () => createOverlays(img, allBboxData);
        }
      }
    });
  }
  function toTime(v) {
    if (v == null) return NaN;
    if (typeof v === 'number') return v;
    const t = Date.parse(v);
    return isNaN(t) ? NaN : t;
  }
  function fmtMMSS(ms) {
    if (!isFinite(ms) || ms < 0) ms = 0;
    const sec = Math.floor(ms / 1000);
    const m = Math.floor(sec / 60);
    const s = sec % 60;
    return m + ':' + String(s).padStart(2, '0');
  }
  for (let i = 0; i < ROW_META.length; i++) {
    const m = ROW_META[i] || {};
    const tid = m.trajectory_id ?? 'default';
    const t = toTime(m.timestamp);
    if (isNaN(t)) continue;
    const cur = bounds.get(tid) || {
      min: Number.POSITIVE_INFINITY,
      max: Number.NEGATIVE_INFINITY,
    };
    if (t < cur.min) cur.min = t;
    if (t > cur.max) cur.max = t;
    bounds.set(tid, cur);
  }

  function updateProgress(rowIdx) {
    if (rowIdx < 0 || rowIdx >= ROW_META.length) return;
    const m = ROW_META[rowIdx] || {};
    const tid = m.trajectory_id ?? 'default';
    const t = toTime(m.timestamp);
    const b = bounds.get(tid);
    const bar = document.getElementById('progressBar');
    const curEl = document.getElementById('curTime');
    const idEl = document.getElementById('trajId');
    const totalEl = document.getElementById('totalTime');
    const ticksEl = document.getElementById('progressTicks');
    if (
      !b ||
      isNaN(t) ||
      !(typeof b.min === 'number') ||
      !(typeof b.max === 'number') ||
      b.min === Infinity ||
      b.max === -Infinity ||
      b.max <= b.min
    ) {
      bar.style.width = '0%';
      curEl.textContent = '0:00';
      idEl.textContent = 'traj ' + tid;
      totalEl.textContent = '0:00';
      if (ticksEl) ticksEl.replaceChildren();
      return;
    }
    const total = Math.max(0, b.max - b.min);
    const elapsed = Math.max(0, t - b.min);
    const ratio = total > 0 ? Math.max(0, Math.min(1, elapsed / total)) : 0;
    bar.style.width = (ratio * 100).toFixed(1) + '%';
    curEl.textContent = fmtMMSS(elapsed);
    idEl.textContent = 'traj ' + tid;
    totalEl.textContent = fmtMMSS(total);
    const w = overlayImg.clientWidth;
    if (w && w > 0) {
      progressWrap.style.width = w + 'px';
    }
    const ticksEl2 = document.getElementById('progressTicks');
    if (ticksEl2) {
      const frag = document.createDocumentFragment();
      ticksEl2.replaceChildren();
      for (let i = 0; i < ROW_META.length; i++) {
        const rm = ROW_META[i] || {};
        if ((rm.trajectory_id ?? 'default') !== tid) continue;
        const ti = toTime(rm.timestamp);
        if (isNaN(ti)) continue;
        const ri = total > 0 ? Math.max(0, Math.min(1, (ti - b.min) / total)) : 0;
        const tick = document.createElement('div');
        tick.style.position = 'absolute';
        tick.style.left = ri * 100 + '%';
        tick.style.top = '0';
        tick.style.bottom = '0';
        const isCurrent = i === rowIdx;
        tick.style.width = isCurrent ? '3px' : '1px';
        tick.style.background = isCurrent ? '#ffffff' : '#cbd5e1';
        tick.style.opacity = isCurrent ? '1' : '0.6';
        frag.appendChild(tick);
      }
      ticksEl2.appendChild(frag);
    }
  }

  function getRowEl(row) {
    const rowEls = Array.from(document.querySelectorAll('tbody tr'));
    return rowEls[row] || null;
  }
  function scrollToRow(row) {
    const el = getRowEl(row);
    if (!el) return;
    try {
      el.scrollIntoView({ block: 'center' });
    } catch (e) {
      const top = el.getBoundingClientRect().top + window.scrollY - window.innerHeight / 2;
      window.scrollTo(0, Math.max(0, top));
    }
  }
  function showOverlay(row, img) {
    const sel = 'img.trace-img[data-row="' + row + '"][data-img="' + img + '"]';
    const el = document.querySelector(sel);
    if (!el) return;

    current.row = row;
    current.img = img;
    overlayImg.src = el.src;
    overlay.style.display = 'flex';
    progressWrap.style.display = 'block';
    scrollToRow(row);
    updateProgress(row);

    // Create overlays for full-screen preview
    const allBboxData = rowBboxes(row);
    if (allBboxData) {
      if (overlayImg.complete && overlayImg.naturalWidth > 0) {
        createFullScreenOverlays(overlayImg, allBboxData);
      } else {
        overlayImg.onload = () => createFullScreenOverlays(overlayImg, allBboxData);
      }
    }
  }
  function hideOverlay() {
    overlay.style.display = 'none';
    progressWrap.style.display = 'none';
    current.row = -1;
    current.img = -1;

    // Clean up full-screen overlays
    const container = document.getElementById('overlayImgContainer');
    container.querySelectorAll('.overlay-bbox, .overlay-label').forEach((el) => el.remove());
  }
  window.addEventListener('resize', () => {
    if (overlay.style.display === 'flex' && progressWrap.style.display === 'block') {
      const w = overlayImg.clientWidth;
      if (w && w > 0) progressWrap.style.width = w + 'px';

      // Update full-screen overlays on resize
      if (current.row >= 0) {
        const allBboxData = rowBboxes(current.row);
        if (allBboxData) {
          setTimeout(() => createFullScreenOverlays(overlayImg, allBboxData), 100);
        }
      }
    }
  });
  function maxImgIndex(row) {
    const sel = 'img.trace-img[data-row="' + row + '"]';
    const imgs = document.querySelectorAll(sel);
    return imgs.length - 1;
  }
  function navigate(dxRow, dxImg) {
    if (current.row === -1) return;
    let newRow = current.row + dxRow;
    const rowEls = Array.from(document.querySelectorAll('tbody tr'));
    const clampRow = (r) => {
      if (r < 0) return 0;
      if (r >= rowEls.length) return rowEls.length - 1;
      return r;
    };
    newRow = clampRow(newRow);
    let newImg = current.img + dxImg;
    const maxIdx = maxImgIndex(newRow);
    if (maxIdx < 0) return;
    if (newImg < 0) newImg = 0;
    if (newImg > maxIdx) newImg = maxIdx;
    scrollToRow(newRow);
    showOverlay(newRow, newImg);
    updateProgress(newRow);
  }
  // Event listeners
  document.addEventListener('click', (e) => {
    const t = e.target;
    if (t && t.classList && t.classList.contains('trace-img')) {
      const row = parseInt(t.getAttribute('data-row'));
      const img = parseInt(t.getAttribute('data-img'));
      showOverlay(row, img);
    } else if (t && t.id === 'overlay') {
      hideOverlay();
    }
  });
  window.addEventListener('keydown', (e) => {
    if (overlay.style.display !== 'flex') return;
    switch (e.key) {
      case 'Escape':
        hideOverlay();
        break;
      case 'ArrowLeft':
        e.preventDefault();
        navigate(0, -1);
        break;
      case 'ArrowRight':
        e.preventDefault();
        navigate(0, +1);
        break;
      case 'ArrowUp':
        e.preventDefault();
        navigate(-1, 0);
        break;
      case 'ArrowDown':
        e.preventDefault();
        navigate(+1, 0);
        break;
    }
  });

  // Checkbox event listeners
  document.getElementById('overlaySnapshotCheckbox').addEventListener('change', updateAllOverlays);

  // Sync checkboxes and handle fullscreen checkbox changes
  document.getElementById('overlaySnapshotCheckbox').addEventListener('change', function () {
    document.getElementById('overlaySnapshotCheckboxFullscreen').checked = this.checked;
  });

  document
    .getElementById('overlaySnapshotCheckboxFullscreen')
    .addEventListener('change', function () {
      document.getElementById('overlaySnapshotCheckbox').checked = this.checked;
      updateAllOverlays();

      // Update fullscreen overlays if currently in fullscreen mode
      if (current.row >= 0) {
        const allBboxData = rowBboxes(current.row);
        if (allBboxData) {
          const overlayImg = document.getElementById('overlayImg');
          if (overlayImg.complete && overlayImg.naturalWidth > 0) {
            createFullScreenOverlays(overlayImg, allBboxData);
          }
        }
      }
    });

  // Initialize overlays when page loads
  document.addEventListener('DOMContentLoaded', () => {
    setTimeout(updateAllOverlays, 100); // Small delay to ensure images are loaded
  });

  // Update overlays when window resizes
  window.addEventListener('resize', () => {
    setTimeout(updateAllOverlays, 100);
  });
})();
