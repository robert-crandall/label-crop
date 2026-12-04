#!/usr/bin/env bash
# End-to-end smoke test executed on the CI host against the untouched
# label-crop:ci production image.
# Verifies:
#   1. cups-browsed and python3 are absent from the runtime image
#   2. Avahi publishes Label_Crop with AirPrint URF + _universal._sub._ipp._tcp,
#      and does NOT publish KNAON_Y486AP
#   3. 2-hop CUPS pipeline converts both a 2-page Amazon US Letter PDF and an
#      Apple AirPrint image/urf (UNIRAST) job into exact 4x6 @ 200dpi sGray
#      PWG-Raster (800x1200 px, RaS2) delivered to the mock IPP printer
#   4. Non-label prose PDF aborts cleanly without forwarding or pausing the queue
set -euo pipefail

IMAGE="${1:-label-crop:ci}"
MOCK_PORT="${MOCK_IPP_PORT:-8631}"
TEST_CUPS_PORT="${TEST_CUPS_PORT:-1631}"

WORK_DIR="$(mktemp -d /tmp/label-crop-smoke-XXXXXX)"
CAPTURE_DIR="${WORK_DIR}/captured"
FIXTURE_DIR="${WORK_DIR}/fixtures"
mkdir -p "$CAPTURE_DIR" "$FIXTURE_DIR"
chmod 0755 "$WORK_DIR" "$FIXTURE_DIR"

MOCK_PID=""
CID=""

# shellcheck disable=SC2329
cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  if [[ -n "$CID" ]]; then
    if [[ "$rc" -ne 0 ]]; then
      echo "=== container logs ===" >&2
      docker logs "$CID" >&2 || true
    fi
    docker rm -fv "$CID" >/dev/null 2>&1 || true
  fi
  if [[ -n "$MOCK_PID" ]] && kill -0 "$MOCK_PID" 2>/dev/null; then
    kill "$MOCK_PID" 2>/dev/null || true
    wait "$MOCK_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK_DIR"
  exit "$rc"
}
trap cleanup EXIT INT TERM

# 1. Verify runtime image hygiene (no cups-browsed, no python3).
docker run --rm --entrypoint /bin/bash "$IMAGE" -euo pipefail -c '
  if dpkg -s cups-browsed >/dev/null 2>&1; then
    echo "FAIL: cups-browsed must not be installed" >&2
    exit 1
  fi
  if command -v python3 >/dev/null 2>&1; then
    echo "FAIL: python3 should not be installed in the Rust runtime image" >&2
    exit 1
  fi
  test -x /usr/lib/cups/filter/label-crop
  test -x /usr/lib/cups/backend/labelcrop
'

# 2. Generate self-contained test fixtures (2-page Amazon PDF, Apple URF, prose PDF)
#    using pure stdlib Python on the CI host (no third-party packages required).
python3 - "$FIXTURE_DIR" <<'PY'
import pathlib
import struct
import sys

out_dir = pathlib.Path(sys.argv[1])


def make_pdf(pages_ops: list[bytes]) -> bytes:
    """Build a minimal valid US Letter PDF with raw drawing operators per page."""
    objs: list[bytes] = []
    # Obj 1 = Catalog, Obj 2 = Pages, then pairs (Page, Content).
    page_ids = []
    next_id = 3
    page_objs = []
    for ops in pages_ops:
        page_id = next_id
        content_id = next_id + 1
        next_id += 2
        page_ids.append(page_id)
        page_objs.append(
            f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content_id} 0 R >>".encode()
        )
        page_objs.append(
            f"<< /Length {len(ops)} >>\nstream\n".encode() + ops + b"\nendstream"
        )

    kids = " ".join(f"{pid} 0 R" for pid in page_ids)
    objs.append(b"<< /Type /Catalog /Pages 2 0 R >>")
    objs.append(f"<< /Type /Pages /Kids [{kids}] /Count {len(page_ids)} >>".encode())
    objs.extend(page_objs)

    buf = bytearray(b"%PDF-1.4\n")
    offsets = [0]
    for idx, body in enumerate(objs, start=1):
        offsets.append(len(buf))
        buf += f"{idx} 0 obj\n".encode() + body + b"\nendobj\n"
    xref_pos = len(buf)
    buf += f"xref\n0 {len(objs) + 1}\n0000000000 65535 f \n".encode()
    for off in offsets[1:]:
        buf += f"{off:010d} 00000 n \n".encode()
    buf += (
        f"trailer\n<< /Size {len(objs) + 1} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n"
    ).encode()
    return bytes(buf)


# Page 1: Amazon-style US Letter with landscape 6x4 label (border + dense barcode)
# in the top half, dashed cut line in middle, and instructions below.
p1 = ["0 0 0 rg 0 0 0 RG 2 w", "90 450 432 288 re S"]
bx = 140.0
i = 0
while bx + 2.0 < 470.0:
    bw = 2.4 if i % 3 == 0 else 1.6
    gw = 1.6 if i % 2 == 0 else 2.4
    p1.append(f"{bx:.2f} 475 {bw:.2f} 90 re f")
    bx += bw + gw
    i += 1
p1.append("[8 6] 0 d 1 w 36 396 m 576 396 l S [] 0 d")
for row in range(6):
    y = 300 - row * 28
    p1.append(f"72 {y} 420 6 re f")

# Page 2: prose-only return instructions (no barcode, no label frame).
p2 = ["0 0 0 rg"]
for row in range(12):
    y = 700 - row * 36
    x = 72
    for word in range(7):
        p2.append(f"{x} {y} 42 7 re f")
        x += 58

(out_dir / "amazon-return.pdf").write_bytes(
    make_pdf(["\n".join(p1).encode(), "\n".join(p2).encode()])
)
(out_dir / "prose-only.pdf").write_bytes(make_pdf(["\n".join(p2).encode()]))


def encode_urf_w8_page(width: int, height: int, dpi: int, rows: list[bytes]) -> bytes:
    hdr = bytearray(32)
    hdr[0] = 8  # bpp
    hdr[1] = 0  # W8 grayscale
    struct.pack_into(">III", hdr, 12, width, height, dpi)
    out = bytearray(hdr)
    for row in rows:
        out.append(0)  # line repeat = 0 (1 line)
        x = 0
        while x < width:
            run = 1
            while x + run < width and run < 128 and row[x + run] == row[x]:
                run += 1
            if run >= 2:
                out.append(run - 1)
                out.append(row[x])
                x += run
            else:
                start = x
                x += 1
                while x < width and (x - start) < 128:
                    if x + 1 < width and row[x] == row[x + 1]:
                        break
                    x += 1
                lit_len = x - start
                if lit_len == 1:
                    out.append(0x00)
                    out.append(row[start])
                else:
                    out.append(257 - lit_len)
                    out.extend(row[start:x])
    return bytes(out)


# Apple AirPrint UNIRAST US Letter @ 100 dpi (850x1100) with top-half 6x4 label + barcode.
w, h = 850, 1100
rows = [bytearray([255] * w) for _ in range(h)]
for x in range(125, 725):
    for y in list(range(60, 64)) + list(range(456, 460)):
        rows[y][x] = 0
for y in range(60, 460):
    for x in list(range(125, 129)) + list(range(721, 725)):
        rows[y][x] = 0
bx = 200
i = 0
while bx + 2 < 640:
    bw = 3 if i % 3 == 0 else 2
    gw = 2 if i % 2 == 0 else 3
    for y in range(280, 400):
        for x in range(bx, min(bx + bw, 640)):
            rows[y][x] = 0
    bx += bw + gw
    i += 1

urf_payload = b"UNIRAST\0" + struct.pack(">I", 1) + encode_urf_w8_page(
    w, h, 100, [bytes(r) for r in rows]
)
(out_dir / "airprint-label.urf").write_bytes(urf_payload)
PY

# 3. Start minimal mock IPP/1.1 printer on the CI host capturing received payloads.
python3 - "$CAPTURE_DIR" "$MOCK_PORT" <<'PY' &
import http.server
import pathlib
import struct
import sys

capture_dir = pathlib.Path(sys.argv[1])
port = int(sys.argv[2])
counter = 0


def parse_ipp_request(body: bytes):
    if len(body) < 8:
        return 0, 1, b""
    _ver, op_id, req_id = struct.unpack(">HHI", body[:8])
    pos = 8
    n = len(body)
    while pos < n:
        tag = body[pos]
        pos += 1
        if tag == 0x03:
            return op_id, req_id, body[pos:]
        if tag <= 0x0F:
            continue
        if pos + 2 > n:
            break
        name_len = struct.unpack(">H", body[pos : pos + 2])[0]
        pos += 2 + name_len
        if pos + 2 > n:
            break
        val_len = struct.unpack(">H", body[pos : pos + 2])[0]
        pos += 2 + val_len
    return op_id, req_id, b""


def ipp_attr(tag: int, name: str, value: bytes) -> bytes:
    nb = name.encode("utf-8")
    return bytes([tag]) + struct.pack(">H", len(nb)) + nb + struct.pack(">H", len(value)) + value


def ipp_response(req_id: int, extra_group: bytes = b"") -> bytes:
    out = bytearray(struct.pack(">HHI", 0x0200, 0x0000, req_id))
    out.append(0x01)
    out += ipp_attr(0x47, "attributes-charset", b"utf-8")
    out += ipp_attr(0x48, "attributes-natural-language", b"en")
    out += extra_group
    out.append(0x03)
    return bytes(out)


class MockIppHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        sys.stderr.write("MOCK-IPP: " + (fmt % args) + "\n")
        sys.stderr.flush()

    def _read_body(self) -> bytes:
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            chunks = []
            while True:
                line = self.rfile.readline().strip()
                if not line:
                    break
                size = int(line.split(b";", 1)[0], 16)
                if size == 0:
                    self.rfile.readline()
                    break
                chunks.append(self.rfile.read(size))
                self.rfile.readline()
            return b"".join(chunks)
        length = int(self.headers.get("Content-Length", "0"))
        return self.rfile.read(length) if length else b""

    def do_POST(self):
        global counter
        body = self._read_body()
        op_id, req_id, doc = parse_ipp_request(body)
        extra = bytearray()
        if op_id in (0x0002, 0x0006):  # Print-Job or Send-Document
            counter += 1
            (capture_dir / f"job-{counter:03d}.bin").write_bytes(doc)
            extra.append(0x02)
            extra += ipp_attr(0x21, "job-id", struct.pack(">I", counter))
            extra += ipp_attr(0x23, "job-state", struct.pack(">I", 9))
            extra += ipp_attr(0x44, "job-state-reasons", b"job-completed-successfully")
        elif op_id == 0x0005:  # Create-Job
            extra.append(0x02)
            extra += ipp_attr(0x21, "job-id", struct.pack(">I", counter + 1))
            extra += ipp_attr(0x23, "job-state", struct.pack(">I", 5))
        elif op_id == 0x000B:  # Get-Printer-Attributes
            extra.append(0x04)
            extra += ipp_attr(0x23, "printer-state", struct.pack(">I", 3))
            extra += ipp_attr(0x44, "printer-state-reasons", b"none")
            extra += ipp_attr(0x49, "document-format-supported", b"image/pwg-raster")
            extra += ipp_attr(0x49, "", b"image/urf")
        resp = ipp_response(req_id, bytes(extra))
        self.send_response(200)
        self.send_header("Content-Type", "application/ipp")
        self.send_header("Content-Length", str(len(resp)))
        self.end_headers()
        self.wfile.write(resp)


server = http.server.ThreadingHTTPServer(("127.0.0.1", port), MockIppHandler)
server.serve_forever()
PY
MOCK_PID=$!

# 4. Launch the untouched production container on host networking pointing at the mock printer.
CID=$(docker run -d \
  --network host \
  -e "PRINTER_URI=ipp://127.0.0.1:${MOCK_PORT}/ipp/print" \
  -e "CUPS_PORT=${TEST_CUPS_PORT}" \
  -e "CUPS_LOG_LEVEL=debug" \
  -v "${FIXTURE_DIR}:/fixtures:ro" \
  "$IMAGE")

# Wait for both CUPS queues to become ready.
for _ in $(seq 1 60); do
  if docker exec "$CID" lpstat -h /run/cups/cups.sock -p Label_Crop >/dev/null 2>&1 && \
     docker exec "$CID" lpstat -h /run/cups/cups.sock -p KNAON_Y486AP >/dev/null 2>&1; then
    break
  fi
  sleep 0.5
done
docker exec "$CID" lpstat -h /run/cups/cups.sock -p Label_Crop
docker exec "$CID" lpstat -h /run/cups/cups.sock -p KNAON_Y486AP

# 5. Verify Avahi AirPrint advertisement (Label_Crop with URF + _universal; no KNAON_Y486AP).
AVAHI_OUT=""
for _ in $(seq 1 20); do
  AVAHI_OUT="$(docker exec "$CID" avahi-browse -r -t _ipp._tcp 2>/dev/null || true)"
  if grep -q "Label Auto-Crop" <<<"$AVAHI_OUT" && grep -q "URF=" <<<"$AVAHI_OUT"; then
    break
  fi
  sleep 0.5
done
echo "$AVAHI_OUT"
grep -q "Label Auto-Crop" <<<"$AVAHI_OUT"
grep -q "URF=" <<<"$AVAHI_OUT"
if grep -q "KNAON_Y486AP" <<<"$AVAHI_OUT"; then
  echo "FAIL: internal KNAON_Y486AP queue must not be advertised over mDNS" >&2
  exit 1
fi
UNIV_OUT="$(docker exec "$CID" avahi-browse -t _universal._sub._ipp._tcp 2>/dev/null || true)"
echo "$UNIV_OUT"
grep -q "Label Auto-Crop" <<<"$UNIV_OUT"

wait_for_capture() {
  local expected_count="$1"
  for _ in $(seq 1 60); do
    local count
    count=$(find "$CAPTURE_DIR" -maxdepth 1 -name 'job-*.bin' | wc -l | tr -d ' ')
    if [[ "$count" -ge "$expected_count" ]]; then
      return 0
    fi
    sleep 0.5
  done
  echo "FAIL: timed out waiting for captured job #${expected_count}" >&2
  return 1
}

# 6. Submit 2-page Amazon PDF -> expect 1 PWG-Raster 800x1200@200dpi sGray page.
docker exec "$CID" lp -h /run/cups/cups.sock -d Label_Crop /fixtures/amazon-return.pdf
wait_for_capture 1

# 7. Submit Apple AirPrint UNIRAST (.urf) -> expect 1 PWG-Raster 800x1200@200dpi sGray page.
docker exec "$CID" lp -h /run/cups/cups.sock -d Label_Crop -o document-format=image/urf /fixtures/airprint-label.urf
wait_for_capture 2

# 8. Submit prose-only PDF -> wait for job to finish/abort, verify zero forwarded jobs and idle queue.
PROSE_SUBMIT="$(docker exec "$CID" lp -h /run/cups/cups.sock -d Label_Crop /fixtures/prose-only.pdf)"
echo "$PROSE_SUBMIT"
PROSE_JOB_ID="$(awk '{print $4}' <<<"$PROSE_SUBMIT")"
if [[ -z "$PROSE_JOB_ID" ]]; then
  echo "FAIL: could not parse CUPS job ID from: ${PROSE_SUBMIT}" >&2
  exit 1
fi
PROSE_DONE=0
for _ in $(seq 1 40); do
  if ! docker exec "$CID" lpstat -h /run/cups/cups.sock -W not-completed -o Label_Crop 2>/dev/null | grep -Fq "$PROSE_JOB_ID"; then
    PROSE_DONE=1
    break
  fi
  sleep 0.5
done
if [[ "$PROSE_DONE" -ne 1 ]]; then
  echo "FAIL: prose-only job ${PROSE_JOB_ID} hung in active queue" >&2
  exit 1
fi
CAPTURED_COUNT=$(find "$CAPTURE_DIR" -maxdepth 1 -name 'job-*.bin' | wc -l | tr -d ' ')
if [[ "$CAPTURED_COUNT" -ne 2 ]]; then
  echo "FAIL: prose-only PDF must not forward a job (got ${CAPTURED_COUNT} captured)" >&2
  exit 1
fi
QUEUE_STATE="$(docker exec "$CID" lpstat -h /run/cups/cups.sock -p Label_Crop)"
echo "$QUEUE_STATE"
if grep -qi "disabled" <<<"$QUEUE_STATE"; then
  echo "FAIL: Label_Crop queue paused after aborted prose job" >&2
  exit 1
fi

# 9. Verify captured PWG-Raster payloads (magic RaS2, 1 page each, 800x1200 @ 200dpi 8-bit sGray, non-blank).
python3 - "$CAPTURE_DIR" <<'PY'
import pathlib
import struct
import sys

capture_dir = pathlib.Path(sys.argv[1])
files = sorted(capture_dir.glob("job-*.bin"))
assert len(files) == 2, f"expected 2 captured jobs, got {len(files)}"


def verify_pwg_raster(path: pathlib.Path) -> None:
    data = path.read_bytes()
    assert data[:4] == b"RaS2", f"{path.name}: expected PWG-Raster RaS2, got {data[:16]!r}"
    pos = 4
    pages = 0
    while pos < len(data):
        assert pos + 1796 <= len(data), f"{path.name}: truncated PWG page header at {pos}"
        hdr = data[pos : pos + 1796]
        pos += 1796
        hw_res_x, hw_res_y = struct.unpack(">II", hdr[276:284])
        width, height = struct.unpack(">II", hdr[372:380])
        bpc, bpp = struct.unpack(">II", hdr[384:392])
        colorspace = struct.unpack(">I", hdr[400:404])[0]
        assert (hw_res_x, hw_res_y) == (200, 200), f"{path.name}: dpi={(hw_res_x, hw_res_y)}"
        assert (width, height) == (800, 1200), f"{path.name}: dims={(width, height)}"
        assert (bpc, bpp) == (8, 8), f"{path.name}: bpc/bpp={(bpc, bpp)}"
        assert colorspace in (18, 3), f"{path.name}: unexpected colorspace {colorspace}"

        # Decode PWG PackBits rows and confirm non-blank thermal ink.
        dark_pixels = 0
        y = 0
        while y < height:
            assert pos < len(data), f"{path.name}: truncated at row {y}"
            line_repeat = data[pos] + 1
            pos += 1
            row_dark = 0
            x = 0
            while x < width:
                code = data[pos]
                pos += 1
                if code < 128:
                    count = code + 1
                    px = data[pos]
                    pos += 1
                    if px < 160:
                        row_dark += count
                    x += count
                else:
                    count = 257 - code
                    seg = data[pos : pos + count]
                    pos += count
                    row_dark += sum(1 for px in seg if px < 160)
                    x += count
            dark_pixels += row_dark * line_repeat
            y += line_repeat
        assert dark_pixels > 5000, f"{path.name}: page {pages} looks blank ({dark_pixels} dark px)"
        pages += 1
    assert pages == 1, f"{path.name}: expected exactly 1 cropped page, got {pages}"
    print(f"OK: {path.name} -> 1 page, 800x1200 @ 200dpi sGray PWG-Raster")


for f in files:
    verify_pwg_raster(f)
PY

echo "ALL SMOKE CHECKS PASSED"
