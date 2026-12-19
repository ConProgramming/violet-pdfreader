"""Generate a small genuine two-page PDF with compressed vector and text streams."""
from pathlib import Path
import zlib

def stream(data):
    compressed = zlib.compress(data.encode("ascii"))
    return f"<< /Length {len(compressed)} /Filter /FlateDecode >>\nstream\n".encode() + compressed + b"\nendstream"

def text(x, y, size, content, font="F1"):
    return f"BT /{font} {size} Tf {x} {y} Td ({content}) Tj ET\n"

p1 = """0.09 0.13 0.24 rg 0 612 432 36 re f
0.30 0.42 0.85 rg 27 438 378 80 re f
0.91 0.93 0.98 rg 27 170 378 226 re f
0.1 0.18 0.30 RG 2 w 42 216 m 390 216 l S
0.32 0.63 0.81 rg 70 216 42 100 re f
0.30 0.42 0.85 rg 145 216 42 146 re f
0.17 0.26 0.55 rg 220 216 42 122 re f
0.19 0.63 0.48 rg 295 216 42 166 re f
0.10 0.13 0.20 rg
""" + text(27, 564, 10, "VIOLET  /  DOCUMENT LAB") + text(27, 536, 26, "Quarterly brief", "F2") + "1 1 1 rg\n" + text(45, 483, 17, "Native PDF rendering", "F2") + text(45, 460, 11, "Vector charts, real text and compressed streams") + "0.1 0.15 0.25 rg\n" + text(45, 367, 14, "Illustrative performance") + text(75, 194, 10, "Jan") + text(150, 194, 10, "Feb") + text(225, 194, 10, "Mar") + text(300, 194, 10, "Apr") + text(27, 132, 14, "Executive summary", "F2") + text(27, 105, 12, "Violet parses and renders this document locally.") + text(27, 86, 12, "Find the word efficiency to navigate both pages.") + text(27, 30, 10, "Synthetic fixture / Page 1 of 2")
p2 = """0.09 0.13 0.24 rg 0 612 432 36 re f
0.90 0.95 0.92 rg 27 362 378 145 re f
0.12 0.39 0.27 rg 27 340 378 8 re f
0.10 0.13 0.20 rg
""" + text(27, 564, 10, "VIOLET  /  DOCUMENT LAB") + text(27, 536, 26, "Action plan", "F2") + text(45, 469, 17, "Improve efficiency", "F2") + text(45, 443, 12, "Complete local workflows with offline documents.") + text(45, 422, 12, "Preserve selectable text for practical research.") + text(45, 401, 12, "Move more productivity tools onto the handset.") + text(27, 304, 15, "Milestones", "F2") + text(27, 272, 12, "01   Open a document") + text(27, 242, 12, "02   Render each page on device") + text(27, 212, 12, "03   Navigate and zoom real content") + text(27, 182, 12, "04   Search the efficiency keyword") + text(27, 30, 10, "Synthetic fixture / Page 2 of 2")
objs = [
    b"<< /Type /Catalog /Pages 2 0 R >>",
    b"<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>",
    b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 432 612] /Resources << /Font << /F1 5 0 R /F2 6 0 R >> >> /Contents 7 0 R >>",
    b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 432 612] /Resources << /Font << /F1 5 0 R /F2 6 0 R >> >> /Contents 8 0 R >>",
    b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold >>",
    stream(p1), stream(p2),
    b"<< /Title (Quarterly Brief) /Producer (Violet Native PDF Fixture) >>",
]
out = bytearray(b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n")
offsets=[]
for i, obj in enumerate(objs,1):
    offsets.append(len(out))
    out.extend(f"{i} 0 obj\n".encode() + obj + b"\nendobj\n")
xref=len(out)
out.extend(f"xref\n0 {len(objs)+1}\n0000000000 65535 f \n".encode())
for offset in offsets:
    out.extend(f"{offset:010d} 00000 n \n".encode())
out.extend(f"trailer\n<< /Size {len(objs)+1} /Root 1 0 R /Info 9 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode())
Path(__file__).with_name("quarterly-brief.pdf").write_bytes(out)
