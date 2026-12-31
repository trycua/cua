"""Saving a trace keeps PNG screenshots as they were taken, with the same pixels."""

from io import BytesIO

import pytest
from cua_bench.tracing import Tracing
from datasets import Image as HFImage
from datasets import Sequence, load_from_disk
from PIL import ExifTags, Image


def _encoded(mode: str = "RGB", format: str = "PNG", **options) -> bytes:
    image = Image.effect_noise((40, 30), 80).convert(mode)
    out = BytesIO()
    # Not Pillow's default compression, so the bytes tell a second encoding apart.
    image.save(out, format=format, **{"compress_level": 1, **options})
    return out.getvalue()


def _save(tmp_path, images, **options):
    tracing = Tracing(env=None)
    tracing.start()
    for index, image in enumerate(images):
        tracing.record("keep" if index % 2 == 0 else "drop", {"step": index}, [image])
    tracing.save_to_disk(str(tmp_path / "trace"), **options)
    return load_from_disk(str(tmp_path / "trace"))


def _stored_files(tmp_path, images, save_pngs):
    """The image file each row holds, or points to."""
    trace = _save(tmp_path, images, save_pngs=save_pngs)
    if save_pngs:
        return [(tmp_path / "trace" / row["data_images"][0]).read_bytes() for row in trace]
    trace = trace.cast_column("data_images", Sequence(HFImage(decode=False)))
    return [row["data_images"][0]["bytes"] for row in trace]


@pytest.mark.parametrize("save_pngs", [False, True])
@pytest.mark.parametrize("mode", ["RGB", "RGBA"])
def test_png_screenshots_are_stored_unchanged(tmp_path, save_pngs, mode):
    shots = [_encoded(mode), bytearray(_encoded(mode))]
    assert _stored_files(tmp_path, shots, save_pngs) == [bytes(shot) for shot in shots]


def _rotated() -> bytes:
    exif = Image.Exif()
    exif[ExifTags.Base.Orientation] = 6
    return _encoded(exif=exif)


@pytest.mark.parametrize("save_pngs", [False, True])
@pytest.mark.parametrize(
    "shot",
    [
        pytest.param(_encoded(format="JPEG"), id="jpeg"),
        pytest.param(_encoded("P"), id="palette"),
        pytest.param(_encoded("L"), id="gray"),
        pytest.param(_encoded(transparency=(0, 0, 0)), id="transparent-colour"),
        pytest.param(_rotated(), id="orientation"),
    ],
)
def test_other_images_are_stored_as_rgba_png(tmp_path, save_pngs, shot):
    expected = Image.open(BytesIO(shot)).convert("RGBA")
    [stored] = _stored_files(tmp_path, [shot], save_pngs)
    with Image.open(BytesIO(stored)) as image:
        assert (image.format, image.mode, image.size) == ("PNG", "RGBA", expected.size)
        assert image.tobytes() == expected.tobytes()


@pytest.mark.parametrize("save_pngs", [False, True])
def test_a_cut_off_screenshot_is_refused(tmp_path, save_pngs):
    with pytest.raises(OSError):
        _save(tmp_path, [_encoded()[:-200]], save_pngs=save_pngs)


def test_pil_images_are_compressed_once_for_sidecars(tmp_path, monkeypatch):
    saves = []
    save = Image.Image.save
    monkeypatch.setattr(
        Image.Image, "save", lambda *args, **kwargs: saves.append(1) or save(*args, **kwargs)
    )
    image = Image.new("RGB", (4, 3), "navy")
    [stored] = _stored_files(tmp_path, [image], save_pngs=True)
    assert len(saves) == 1
    assert Image.open(BytesIO(stored)).tobytes() == image.tobytes()


def test_filtering_events_reads_no_images(tmp_path, monkeypatch):
    decoded = []
    decode = HFImage.decode_example
    monkeypatch.setattr(
        HFImage,
        "decode_example",
        lambda *args, **kwargs: decoded.append(1) or decode(*args, **kwargs),
    )
    trace = _save(tmp_path, [_encoded() for _ in range(3)], filter_events=["keep"])
    assert decoded == []
    assert trace["event_name"][:] == ["keep", "keep"]
