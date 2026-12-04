# AirPrint shipping-label auto-cropper (US Letter / A4 -> 4x6 thermal label).
# Built and pushed by .github/workflows/publish.yml to ghcr.io/robert-crandall/label-crop:main.

FROM rust:1.95-bookworm AS rust-build
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN mkdir -p /out && \
    cargo build --locked --release --bin label-crop && \
    strip target/release/label-crop && \
    cp target/release/label-crop /out/label-crop

FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
      avahi-daemon \
      avahi-utils \
      ca-certificates \
      cups \
      cups-filters \
      dbus \
      ghostscript \
      iproute2 \
      libnss-mdns \
      poppler-utils && \
    ! dpkg -s cups-browsed >/dev/null 2>&1 && \
    rm -rf /var/lib/apt/lists/* && \
    sed -i 's/^hosts:.*/hosts:          files mdns4_minimal [NOTFOUND=return] dns/' /etc/nsswitch.conf

RUN mkdir -p /usr/share/label-crop /etc/label-crop

COPY --from=rust-build /out/label-crop /usr/lib/cups/filter/label-crop
COPY knaon-y486ap.ppd label-crop.ppd cupsd.conf.tmpl /usr/share/label-crop/
COPY labelcrop /usr/lib/cups/backend/labelcrop
COPY entrypoint.sh /entrypoint.sh

RUN chmod 0755 /usr/lib/cups/filter/label-crop /usr/lib/cups/backend/labelcrop /entrypoint.sh && \
    chmod 0644 /usr/share/label-crop/knaon-y486ap.ppd \
      /usr/share/label-crop/label-crop.ppd \
      /usr/share/label-crop/cupsd.conf.tmpl

EXPOSE 631

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD lpstat -h /run/cups/cups.sock -p "${PRINTER_NAME:-Label_Crop}" >/dev/null 2>&1 && \
      ([ "${ENABLE_AVAHI:-true}" != "true" ] || avahi-daemon --check >/dev/null 2>&1)

ENTRYPOINT ["/entrypoint.sh"]
