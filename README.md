# label-crop

AirPrint-compatible shipping-label auto-cropper written in Rust. Prints full-page US Letter (`8.5"x11"`) or A4 shipping and Amazon return labels from iPhone/iPad/macOS directly to a 4"x6" thermal label printer.

## How it works

1. Advertises a virtual AirPrint printer (`Label_Crop`, US Letter default, A4 supported) on your LAN via CUPS + Avahi (`_ipp._tcp` + `_universal._sub._ipp._tcp`).
2. Accepts `application/pdf`, Apple AirPrint `image/urf` (`UNIRAST`), `image/png`, and `image/jpeg`.
3. Detects shipping label panels (barcode evidence, cut-line suppression, framed/borderless layouts, and multi-page Amazon return packets where instruction-only pages are skipped), auto-rotates landscape labels to portrait 4"x6", and preserves vector PDFs cleanly via Form XObjects.
4. Forwards cropped 4"x6" pages through a local unshared CUPS target queue (`KNAON_Y486AP` by default) to your IPP/AirPrint thermal printer as 200 DPI monochrome PWG-Raster.
5. Aborts cleanly without pausing the queue when a job contains no shipping label (for example, prose-only instruction sheets).

## Quick start (Docker Compose)

Host networking is required so Avahi mDNS (`UDP 5353`) can advertise AirPrint on your LAN and resolve `.local` printer hostnames.

```yaml
services:
  label-crop:
    image: ghcr.io/robert-crandall/label-crop:main
    container_name: label-crop
    restart: always
    network_mode: host
    mem_limit: 512m
    environment:
      TZ: America/Los_Angeles
      PRINTER_URI: ipp://Y486AP-c9c3.local:631/ipp/print
      PRINTER_NAME: Label_Crop
      PRINTER_DESCRIPTION: Label Auto-Crop (4x6)
      PRINTER_LOCATION: Homelab
      DEFAULT_PAPER: Letter
      # If the Docker host already runs avahi-daemon (e.g. Unraid), match its
      # hostname and disable duplicate A/PTR publication to prevent mDNS fights.
      AVAHI_HOST_NAME: my-host
      AVAHI_PUBLISH_ADDRESSES: "no"
    tmpfs:
      - /tmp:size=128m,mode=1777
      - /var/spool/cups:size=128m
      - /var/log/cups:size=32m
```

## Environment variables

| Variable | Default | Description |
| --- | --- | --- |
| `PRINTER_URI` | `ipp://Y486AP-c9c3.local:631/ipp/print` | Target 4"x6" IPP/AirPrint thermal printer URI |
| `PRINTER_NAME` | `Label_Crop` | Virtual CUPS queue name |
| `PRINTER_DESCRIPTION` | `Label Auto-Crop (4x6)` | AirPrint display name shown on iOS/macOS |
| `PRINTER_LOCATION` | `Homelab` | Printer location metadata |
| `TARGET_PRINTER` | `KNAON_Y486AP` | Internal unshared CUPS queue name |
| `DEFAULT_PAPER` | `Letter` | Default virtual AirPrint page size (`Letter` or `A4`) |
| `PADDING_PT` | `3` | Margin added around detected label bounds in PDF points |
| `DETECT_DPI` | `150` | Raster DPI used for label layout detection |
| `CUPS_PORT` | `631` | CUPS IPP listening port |
| `CUPS_LOG_LEVEL` | `info` | CUPS log level (`info`, `debug`, etc.) |
| `CUPS_SERVER_ALIASES` | `${AVAHI_HOST_NAME} ${AVAHI_HOST_NAME}.local` | Explicit CUPS `ServerAlias` values (DNS-rebinding safe) |
| `ENABLE_AVAHI` | `true` | Enable in-container `avahi-daemon` |
| `AVAHI_HOST_NAME` | host short name | mDNS hostname used by Avahi |
| `AVAHI_PUBLISH_ADDRESSES` | `yes` | Set to `no` when the Docker host already runs `avahi-daemon` |
| `AVAHI_INTERFACES` | auto-detected | Comma-separated LAN interfaces for Avahi |

## Development & testing

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
LABEL_CROP_REQUIRE_GS=1 cargo test --locked
shellcheck entrypoint.sh labelcrop ci-smoke.sh

# Full end-to-end Docker + CUPS + Avahi + mock IPP printer smoke test
docker build -t label-crop:ci .
./ci-smoke.sh label-crop:ci
```
