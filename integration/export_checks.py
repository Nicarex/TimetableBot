"""Compare parsed XLSX and iCalendar data, independent of generator metadata."""

from xml.etree import ElementTree
from zipfile import ZipFile


def cells(path, index=1):
    with ZipFile(path) as book:
        strings = [item.findtext("{*}t") for item in ElementTree.fromstring(book.read("xl/sharedStrings.xml"))]
        sheet = ElementTree.fromstring(book.read(f"xl/worksheets/sheet{index}.xml"))
        cells = {}
        for cell in sheet.findall(".//{*}c"):
            value = cell.findtext("{*}v")
            if formula := cell.findtext("{*}f"):
                cells[cell.attrib["r"]] = "=" + formula
            elif value is not None:
                cells[cell.attrib["r"]] = strings[int(value)] if cell.get("t") == "s" else float(value)
        return cells


def events(calendar):
    return sorted([
        event.decoded("DTSTART").isoformat(),
        event.decoded("DTEND").isoformat(),
        str(event["SUMMARY"]),
        str(event["DESCRIPTION"]),
    ] for event in calendar.walk("VEVENT"))
