"""Text files as Windows programs save them."""


def decode_text(content: bytes) -> str:
    """Text as Notepad (UTF-8, UTF-16) or PowerShell's ``>`` (UTF-16) saves it."""
    if content.startswith((b"\xff\xfe", b"\xfe\xff")):
        return content.decode("utf-16", errors="replace")
    return content.decode("utf-8-sig", errors="replace")
