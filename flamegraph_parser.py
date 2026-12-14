#!/usr/bin/env python3
import re
import xml.etree.ElementTree as ET
from pathlib import Path

EXCLUDE = {
    "all",
}

EXCLUDE_REGEX = {
    r"`0x.*",
}

MAX_LINE_LEN = 512
TRUNCATION_MARK = "....."

SVG_PATH = Path.cwd() / "flamegraph.svg"
TXT_PATH = SVG_PATH.with_name("flamegraph.txt")

def truncate_line(line):
    if len(line) <= MAX_LINE_LEN:
        return line
    return line[:MAX_LINE_LEN - len(TRUNCATION_MARK)] + TRUNCATION_MARK

def local_name(tag):
    return tag.rsplit("}", 1)[-1]

def main():
    root = ET.parse(SVG_PATH).getroot()
    parent_map = {child: parent for parent in root.iter() for child in parent}
    exclusions = {item.casefold() for item in EXCLUDE}
    exclusion_patterns = [re.compile(pattern) for pattern in EXCLUDE_REGEX]
    rows = []

    for rect in root.iter():
        if local_name(rect.tag) != "rect":  continue
        parent = parent_map.get(rect)
        title = ""
        if parent is not None:
            title = next(
                (
                    child.text.strip()
                    for child in parent
                    if local_name(child.tag) == "title" and child.text
                ),
                "",
            )
        if not title:  continue

        if any(item in title.casefold() for item in exclusions) or any(
            pattern.search(title) for pattern in exclusion_patterns
        ):  continue

        match = re.search(r"\(([\d,]+)\s+samples(?:,\s*([\d.]+)%)?\)\s*$", title)
        if match:
            samples = int(match.group(1).replace(",", ""))
            percent = match.group(2) or ""
            method = title[:match.start()].rstrip()
        else:
            try:
                samples = int(float(rect.get("width", "0")))
            except ValueError:
                samples = 0
            percent = ""
            method = title
        rows.append((samples, percent, method))
    rows.sort(key=lambda row: row[0], reverse=True)

    with TXT_PATH.open("w", encoding="utf-8") as file:
        file.write("Samples\t\tPercent\t\tMethod\n")
        for samples, percent, method in rows:
            file.write(f"{samples}\t\t{percent}%\t\t{truncate_line(method)}\n")

    print(f"Найдено кадров: {len(rows)}")
    print(f"Файл: {TXT_PATH}")

if __name__ == "__main__":
    main()
