def test_the_local_account_name_can_be_chosen(monkeypatch):
    from cua_sandbox.builder.windows_unattend import generate_autounattend_xml

    monkeypatch.delenv("CUA_WINDOWS_USER", raising=False)
    assert "<Name>User</Name>" in generate_autounattend_xml()
    monkeypatch.setenv("CUA_WINDOWS_USER", "Docker")
    xml = generate_autounattend_xml()
    assert "<Name>Docker</Name>" in xml and "<Username>Docker</Username>" in xml
    assert "<Name>Alice</Name>" in generate_autounattend_xml(username="Alice")


def test_an_account_name_and_a_key_are_only_text_in_the_answer_file():
    import xml.etree.ElementTree as ET

    from cua_sandbox.builder.windows_unattend import generate_autounattend_xml

    name, key = "R&D <x>", "</Key><Evil/>"
    root = ET.fromstring(generate_autounattend_xml(key, username=name).encode())
    texts = [element.text for element in root.iter()]
    assert texts.count(name) == 2 and texts.count(key) == 1
    assert not [element for element in root.iter() if element.tag.endswith("Evil")]
