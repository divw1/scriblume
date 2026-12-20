#!/usr/bin/env python3
"""Write src-tauri/resources/sample.pdf: a small 2-page A5 note with neutral, synthetic text.

The app's tests render it, and the setup self-test (M7) runs OCR on it. No dependencies.
Usage: python3 scripts/make-sample-pdf.py
"""

from pathlib import Path

WIDTH, HEIGHT = 420, 595  # A5 portrait, in points

PAGES = [
    [
        "Sample note",
        "",
        "The quick brown fox jumps over the lazy dog.",
        "",
        "- Render each page at a fixed long edge",
        "- Send the image to the local model",
        "- Join lines that end mid-sentence",
    ],
    [
        "Page two",
        "",
        "1. Pack my box with five dozen liquor jugs.",
        "2. How vexingly quick daft zebras jump!",
        "",
        "End of sample.",
    ],
]


def escape(text: str) -> str:
    return text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")


def content_stream(lines: list[str]) -> bytes:
    ops = ["BT", "/F1 16 Tf", "20 TL", f"40 {HEIGHT - 60} Td"]
    ops += [f"({escape(line)}) '" for line in lines]
    ops.append("ET")
    return "\n".join(ops).encode("latin-1")


def build() -> bytes:
    page_ids = [3 + 2 * i for i in range(len(PAGES))]
    font_id = 3 + 2 * len(PAGES)
    objects = {
        1: b"<< /Type /Catalog /Pages 2 0 R >>",
        2: f"<< /Type /Pages /Kids [{' '.join(f'{p} 0 R' for p in page_ids)}] /Count {len(PAGES)} >>".encode(),
        font_id: b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    }
    for page_id, lines in zip(page_ids, PAGES):
        stream = content_stream(lines)
        objects[page_id] = (
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {WIDTH} {HEIGHT}] "
            f"/Resources << /Font << /F1 {font_id} 0 R >> >> /Contents {page_id + 1} 0 R >>"
        ).encode()
        objects[page_id + 1] = f"<< /Length {len(stream)} >>\nstream\n".encode() + stream + b"\nendstream"

    out = bytearray(b"%PDF-1.4\n")
    offsets = {}
    for obj_id in sorted(objects):
        offsets[obj_id] = len(out)
        out += f"{obj_id} 0 obj\n".encode() + objects[obj_id] + b"\nendobj\n"
    xref = len(out)
    out += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    for obj_id in sorted(objects):
        out += f"{offsets[obj_id]:010d} 00000 n \n".encode()
    out += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    return bytes(out)


if __name__ == "__main__":
    target = Path(__file__).resolve().parent.parent / "src-tauri" / "resources" / "sample.pdf"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(build())
    print(f"wrote {target}")
