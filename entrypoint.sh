#!/usr/bin/env bash
set -euo pipefail

PRINTER_URI="${PRINTER_URI:-ipp://Y486AP-c9c3.local:631/ipp/print}"
PRINTER_NAME="${PRINTER_NAME:-Label_Crop}"
PRINTER_DESCRIPTION="${PRINTER_DESCRIPTION:-Label Auto-Crop (4x6)}"
PRINTER_LOCATION="${PRINTER_LOCATION:-Homelab}"
TARGET_PRINTER="${TARGET_PRINTER:-KNAON_Y486AP}"
DEFAULT_PAPER="${DEFAULT_PAPER:-Letter}"
PADDING_PT="${PADDING_PT:-3}"
DETECT_DPI="${DETECT_DPI:-150}"
CUPS_PORT="${CUPS_PORT:-631}"
CUPS_LOG_LEVEL="${CUPS_LOG_LEVEL:-info}"
AVAHI_HOST_NAME="${AVAHI_HOST_NAME:-$(hostname -s 2>/dev/null || echo label-crop)}"
AVAHI_PUBLISH_ADDRESSES="${AVAHI_PUBLISH_ADDRESSES:-yes}"
AVAHI_INTERFACES="${AVAHI_INTERFACES:-}"
ENABLE_AVAHI="${ENABLE_AVAHI:-true}"
CUPS_SERVER_ALIASES="${CUPS_SERVER_ALIASES:-${AVAHI_HOST_NAME} ${AVAHI_HOST_NAME}.local}"

if [[ ! "$CUPS_PORT" =~ ^[0-9]+$ ]]; then
  echo "ERROR: CUPS_PORT must be numeric (got ${CUPS_PORT})" >&2
  exit 1
fi

if [[ ! "$CUPS_SERVER_ALIASES" =~ ^[A-Za-z0-9._[:space:]-]+$ ]] || [[ "$CUPS_SERVER_ALIASES" == *$'\n'* ]]; then
  echo "ERROR: CUPS_SERVER_ALIASES contains invalid characters" >&2
  exit 1
fi

case "$DEFAULT_PAPER" in
  Letter|A4) ;;
  *)
    echo "ERROR: DEFAULT_PAPER must be Letter or A4 (got ${DEFAULT_PAPER})" >&2
    exit 1
    ;;
esac

mkdir -p /etc/label-crop /etc/cups/ppd /run/cups /run/dbus /run/avahi-daemon \
  /var/spool/cups/tmp /var/cache/cups /var/log/cups
chown root:lp /var/spool/cups /var/spool/cups/tmp /var/cache/cups /run/cups
chmod 0710 /var/spool/cups
chmod 1770 /var/spool/cups/tmp

cat > /etc/label-crop/label-crop.conf <<EOF
PADDING_PT=${PADDING_PT}
DETECT_DPI=${DETECT_DPI}
EOF

sed \
  -e "s|__CUPS_PORT__|${CUPS_PORT}|g" \
  -e "s|__CUPS_LOG_LEVEL__|${CUPS_LOG_LEVEL}|g" \
  -e "s|__CUPS_SERVER_ALIASES__|${CUPS_SERVER_ALIASES}|g" \
  /usr/share/label-crop/cupsd.conf.tmpl > /etc/cups/cupsd.conf
chmod 0640 /etc/cups/cupsd.conf
chown root:lp /etc/cups/cupsd.conf

# Bookworm CUPS 2.4 reads log destinations from cups-files.conf, not cupsd.conf.
cat > /etc/cups/cups-files.conf <<'EOF'
SystemGroup lpadmin root
User lp
Group lp
AccessLog stderr
ErrorLog stderr
PageLog stderr
StateDir /run/cups
RequestRoot /var/spool/cups
TempDir /var/spool/cups/tmp
CacheDir /var/cache/cups
EOF
chmod 0640 /etc/cups/cups-files.conf
chown root:lp /etc/cups/cups-files.conf

# Ensure CUPS recognizes Apple UNIRAST streams even if client omits MIME header.
cat > /etc/cups/label-crop.types <<'EOF'
image/urf urf string(0,UNIRAST<00>)
EOF

detect_avahi_interfaces() {
  if [[ -n "$AVAHI_INTERFACES" ]]; then
    printf '%s' "$AVAHI_INTERFACES"
    return
  fi
  local iface=""
  iface="$(ip -4 route get 1.1.1.1 2>/dev/null | awk '{for (i=1; i<=NF; i++) if ($i=="dev") {print $(i+1); exit}}' || true)"
  if [[ -z "$iface" ]]; then
    iface="$(ip -4 route show default 2>/dev/null | awk '{for (i=1; i<=NF; i++) if ($i=="dev") {print $(i+1); exit}}' || true)"
  fi
  printf '%s' "$iface"
}

AVAHI_PID=""
CUPS_PID=""
DBUS_PID=""

# shellcheck disable=SC2329
cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  for pid in "$CUPS_PID" "$AVAHI_PID" "$DBUS_PID"; do
    if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
    fi
  done
  wait 2>/dev/null || true
  exit "$rc"
}
trap cleanup EXIT INT TERM

if [[ "$ENABLE_AVAHI" == "true" ]]; then
  # Clear stale runtime sockets/PIDs left across in-place container restarts.
  rm -f /run/dbus/system_bus_socket /run/dbus/pid /run/avahi-daemon/pid
  dbus-daemon --system --nofork --nopidfile &
  DBUS_PID=$!
  for _ in $(seq 1 30); do
    if [[ -S /run/dbus/system_bus_socket ]]; then
      break
    fi
    sleep 0.2
  done
  if [[ ! -S /run/dbus/system_bus_socket ]]; then
    echo "ERROR: dbus-daemon failed to create system bus socket" >&2
    exit 1
  fi

  allow_ifaces="$(detect_avahi_interfaces)"
  {
    echo "[server]"
    echo "host-name=${AVAHI_HOST_NAME}"
    echo "use-ipv4=yes"
    echo "use-ipv6=no"
    if [[ -n "$allow_ifaces" ]]; then
      echo "allow-interfaces=${allow_ifaces}"
    fi
    echo "disallow-other-stacks=no"
    echo "enable-dbus=yes"
    echo ""
    echo "[publish]"
    echo "publish-addresses=${AVAHI_PUBLISH_ADDRESSES}"
    echo "publish-hinfo=no"
    echo "publish-workstation=no"
    echo "publish-domain=yes"
    echo ""
    echo "[reflector]"
    echo "enable-reflector=no"
  } > /etc/avahi/avahi-daemon.conf

  echo "INFO: starting avahi-daemon (host-name=${AVAHI_HOST_NAME}, allow-interfaces=${allow_ifaces:-all})" >&2
  avahi-daemon --no-rlimits &
  AVAHI_PID=$!
  for _ in $(seq 1 30); do
    if avahi-daemon --check 2>/dev/null; then
      break
    fi
    sleep 0.2
  done
  if ! avahi-daemon --check 2>/dev/null; then
    echo "ERROR: avahi-daemon failed to become ready" >&2
    exit 1
  fi
fi

echo "INFO: starting cupsd on port ${CUPS_PORT}" >&2
cupsd -f &
CUPS_PID=$!

for _ in $(seq 1 50); do
  if lpstat -h /run/cups/cups.sock -r >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done
if ! lpstat -h /run/cups/cups.sock -r >/dev/null 2>&1; then
  echo "ERROR: cupsd failed to become ready" >&2
  exit 1
fi

# Register physical KNAON Y486AP queue (unshared so iOS only sees Label_Crop).
lpadmin -h /run/cups/cups.sock \
  -p "$TARGET_PRINTER" \
  -v "$PRINTER_URI" \
  -P /usr/share/label-crop/knaon-y486ap.ppd \
  -D "KNAON Y486AP (Internal 4x6 Target)" \
  -L "$PRINTER_LOCATION" \
  -o printer-is-shared=false \
  -o printer-error-policy=retry-job \
  -o media=na_index-4x6_4x6in \
  -E

# Register AirPrint virtual Label_Crop queue (abort-job prevents retry storms on bad jobs).
lpadmin -h /run/cups/cups.sock \
  -p "$PRINTER_NAME" \
  -v "labelcrop://${TARGET_PRINTER}" \
  -P /usr/share/label-crop/label-crop.ppd \
  -D "$PRINTER_DESCRIPTION" \
  -L "$PRINTER_LOCATION" \
  -o printer-is-shared=true \
  -o printer-error-policy=abort-job \
  -o "PageSize=${DEFAULT_PAPER}" \
  -E

lpadmin -h /run/cups/cups.sock -d "$PRINTER_NAME"

echo "INFO: queues ready (${PRINTER_NAME} [${DEFAULT_PAPER}] -> ${TARGET_PRINTER} [${PRINTER_URI}])" >&2

# Supervise all critical background daemons; exit non-zero if any dies so Docker restarts.
pids=("$CUPS_PID")
if [[ -n "$AVAHI_PID" ]]; then
  pids+=("$AVAHI_PID" "$DBUS_PID")
fi
wait -n "${pids[@]}"
rc=$?
echo "ERROR: supervised daemon exited unexpectedly (status=${rc})" >&2
exit "${rc:-1}"
