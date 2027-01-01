// Evaluated by reference. Runtime.getProperties returns a handle per control.
(() => {
  const form = document.querySelector('form[action="/submit"]');
  if (!form) return {};
  const field = form.querySelector('input[name=value][aria-label="verification value"]:enabled');
  const controls = { field, value: field?.value, title: document.title, text: document.body.innerText };
  for (const [index, button] of form.querySelectorAll('button[type=submit]:enabled').entries()) {
    if (button.textContent.trim() === 'Submit') controls['submit' + index] = button;
  }
  return controls;
})()
