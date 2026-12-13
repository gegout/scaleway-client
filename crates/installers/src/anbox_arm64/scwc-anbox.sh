#!/bin/bash
# scwc-anbox: guest-side helper of `scaleway-client anbox`.
#
# Installed by scaleway-client on an Anbox Cloud Appliance instance and run
# as root over SSH. It is fixed text: the client never builds shell text
# from user input, it passes arguments. It uses the official tools only
# (anbox-cloud-appliance, amc, the stream gateway CLI, adb, aapt, pro).
#
# Layout it sets up:
#   Every Anbox service listens on a stable private address on a dummy
#   interface, so that a snapshot restored on another machine, with another
#   public address, still starts. Only what must be public is published on
#   the machine's addresses: HTTPS 443 (through nginx: the viewer page and
#   a reverse proxy to the dashboard and the stream gateway) and the WebRTC
#   ports of coturn. The management APIs (AMS, NATS, gateway, agent, LXD)
#   and ADB are never reachable from outside.
set -euo pipefail

LISTEN=10.171.171.1
DUMMY=scwcanbox0
PROXY_PORT=8445
ETC=/etc/scwc-anbox
PROFILE=$ETC/profile.env
ROOT=/srv/scwc-anbox
WEB=/var/www/scwc
EVENTS=/var/log/nginx/scwc-anbox-events.log
POOL=anbox
SDK_URL_BASE=https://raw.githubusercontent.com/canonical/anbox-streaming-sdk

die() { echo "scwc-anbox: $*" >&2; exit 1; }
a() { command amc "$@" </dev/null; }
gw() { command anbox-cloud-appliance.gateway "$@" </dev/null; }
json() { python3 -c 'import json,os,sys; print(json.dumps({k[2:].lower(): (json.loads(v) if k.startswith("J_") and v[:1] in "[{tfn0123456789-\"" and v not in ("", ) else v) for k, v in os.environ.items() if k[:2] in ("S_", "J_")}, sort_keys=True))'; }
public_ip() { ip -4 -o route get 1.1.1.1 2>/dev/null | sed -n 's/.* src \([0-9.]*\).*/\1/p' | head -1; }
appliance_status() { anbox-cloud-appliance status 2>/dev/null | awk '/^status:/{print $2}'; }
appliance_version() { anbox-cloud-appliance status 2>/dev/null | awk '/^version:/{print $2}'; }
node_online() { a node list 2>/dev/null | grep -q '| online '; }
load_profile() { [ -f "$PROFILE" ] || die "no device profile is installed ($PROFILE)"; . "$PROFILE"; }
inst_field() { a list | awk -F'|' -v n="$1" -v c="$2" '{gsub(/ /,"",$3)} $3==n {v=$c; gsub(/^ +| +$/,"",v); print v; exit}'; }
inst_status() { inst_field "$1" 6; }
ash() { local i=$1; shift; command amc exec "$i" -- anbox-shell "$@" </dev/null; }

# --- host ---------------------------------------------------------------------

cmd_host_setup() {
  mkdir -p "$ETC/tls" "$ROOT/apk" "$ROOT/out" "$WEB/view"
  chmod 700 "$ETC/tls"
  cat > /etc/systemd/network/10-scwc-anbox.netdev <<N
[NetDev]
Name=$DUMMY
Kind=dummy
N
  cat > /etc/systemd/network/10-scwc-anbox.network <<N
[Match]
Name=$DUMMY
[Network]
Address=$LISTEN/32
N
  systemctl restart systemd-networkd
  for _ in $(seq 1 20); do ip -4 -o addr show "$DUMMY" 2>/dev/null | grep -q "$LISTEN" && break; sleep 1; done
  ip -4 -o addr show "$DUMMY" | grep -q "$LISTEN" || die "the stable address $LISTEN did not come up on $DUMMY"

  # Published ports, on any address of this machine (so nothing here names
  # the public address). `output` covers connections this machine makes to
  # its own public address (amc connect does).
  cat > /etc/nftables.conf <<N
#!/usr/sbin/nft -f
table ip scwc_anbox
delete table ip scwc_anbox
table ip scwc_anbox {
  chain prerouting {
    type nat hook prerouting priority dstnat; policy accept;
    iifname != { "$DUMMY", "lo", "amsbr0" } fib daddr type local tcp dport 443 dnat to $LISTEN:$PROXY_PORT
    # TURN and its relay ports (coturn: min-port 60000, max-port 61000).
    # A browser behind a NAT gets its video only through the relay, and
    # the Android container reaches the relay by the public address too,
    # so the bridge of the containers is not excluded here.
    iifname != { "$DUMMY", "lo" } fib daddr type local tcp dport 5349 dnat to $LISTEN
    iifname != { "$DUMMY", "lo" } fib daddr type local udp dport { 5349, 60000-61000 } dnat to $LISTEN
  }
  chain output {
    type nat hook output priority -100; policy accept;
    ip daddr != { 127.0.0.0/8, $LISTEN } fib daddr type local tcp dport 443 dnat to $LISTEN:$PROXY_PORT
    ip daddr != { 127.0.0.0/8, $LISTEN } fib daddr type local tcp dport 5349 dnat to $LISTEN
    ip daddr != { 127.0.0.0/8, $LISTEN } fib daddr type local udp dport { 5349, 60000-61000 } dnat to $LISTEN
  }
}
N
  nft -f /etc/nftables.conf
  systemctl enable nftables >/dev/null 2>&1 || true

  cat > /etc/nginx/conf.d/scwc-anbox.conf <<N
# Written by scaleway-client. The only public HTTPS listener of this machine.
log_format scwc_event '\$time_iso8601 \$arg_event \$arg_session \$arg_detail';
map \$http_upgrade \$scwc_connection { default upgrade; '' close; }
server {
    listen $LISTEN:$PROXY_PORT ssl;
    ssl_certificate $ETC/tls/server.crt;
    ssl_certificate_key $ETC/tls/server.key;
    access_log off;
    client_max_body_size 8m;
    location = /scwc/view { return 302 /scwc/view/; }
    location /scwc/view/ {
        alias $WEB/view/;
        add_header Cache-Control "no-store";
        add_header Referrer-Policy "no-referrer";
    }
    location = /scwc/view/report {
        access_log $EVENTS scwc_event;
        return 204;
    }
    # Joining a session is a stream gateway call that the appliance's own
    # reverse proxy does not forward. Only this one call is published; the
    # gateway checks the token.
    location ~ ^/1\.0/sessions/[A-Za-z0-9]+/join\$ {
        proxy_pass https://$LISTEN:9031;
        proxy_ssl_verify off;
        proxy_http_version 1.1;
        proxy_set_header Host \$host;
    }
    location / {
        proxy_pass https://$LISTEN:443;
        proxy_ssl_verify off;
        proxy_http_version 1.1;
        proxy_set_header Host \$host;
        proxy_set_header Upgrade \$http_upgrade;
        proxy_set_header Connection \$scwc_connection;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering off;
    }
}
N
  rm -f /etc/nginx/sites-enabled/default
  systemctl enable nginx >/dev/null 2>&1 || true
  echo "host prepared: services on $LISTEN, public ports 443/tcp, 5349/tcp+udp, 60000-61000/udp"
}

# The certificate of the public HTTPS listener names the current public
# address. It is generated on the machine and never leaves it.
ensure_certificate() {
  local ipaddr=$1
  if [ -f "$ETC/tls/server.crt" ] && openssl x509 -in "$ETC/tls/server.crt" -noout -ext subjectAltName 2>/dev/null | grep -q "IP Address:$ipaddr\$"; then
    return 0
  fi
  cat > "$ETC/tls/request.cnf" <<N
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = $ipaddr
[ext]
subjectAltName = IP:$ipaddr
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature
extendedKeyUsage = serverAuth
N
  openssl req -x509 -config "$ETC/tls/request.cnf" -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -sha256 -days 397 -keyout "$ETC/tls/server.key" -out "$ETC/tls/server.crt" >/dev/null 2>&1
  chmod 600 "$ETC/tls/server.key" "$ETC/tls/server.crt"
}

# --- Ubuntu Pro and installation ---------------------------------------------------

# The token arrives in the environment (PRO_TOKEN), from a 0600 file the
# client removes. It is written to a root-only file on tmpfs for `pro`.
cmd_pro_attach() {
  if pro api u.pro.status.is_attached.v1 2>/dev/null | grep -q '"is_attached": true'; then
    echo "already attached"; return 0
  fi
  [ -n "${PRO_TOKEN:-}" ] || die "no Ubuntu Pro token was supplied"
  install -m 0600 /dev/null /run/scwc-pro-attach.yaml
  printf 'token: %s\n' "$PRO_TOKEN" > /run/scwc-pro-attach.yaml
  if ! pro attach --attach-config /run/scwc-pro-attach.yaml >/dev/null 2>&1; then
    rm -f /run/scwc-pro-attach.yaml
    die "pro attach failed (is the token valid and does it include Anbox Cloud?)"
  fi
  rm -f /run/scwc-pro-attach.yaml
  echo "attached"
}

cmd_pro_detach() {
  if pro api u.pro.status.is_attached.v1 2>/dev/null | grep -q '"is_attached": true'; then
    pro detach --assume-yes >/dev/null 2>&1 || die "pro detach failed"
    echo "detached"
  else
    echo "not attached"
  fi
}

cmd_install() {
  pro enable anbox-cloud --assume-yes >/dev/null 2>&1 || true
  snap list anbox-cloud-appliance >/dev/null 2>&1 || die "the anbox-cloud-appliance snap is not installed: the Ubuntu Pro subscription must include Anbox Cloud"
  anbox-cloud-appliance prepare-node-script | bash -e >/var/log/scwc-anbox-prepare.log 2>&1 \
    || die "node preparation failed: see /var/log/scwc-anbox-prepare.log"
  grep -q binder /proc/filesystems || modprobe binder_linux 2>/dev/null || true
  grep -q binder /proc/filesystems || die "this kernel has no binder support after node preparation"
  echo "installed anbox-cloud-appliance $(snap list anbox-cloud-appliance | awk 'NR==2{print $2, "rev", $3}')"
}

cmd_init() {
  local size_gb=${1:?storage size in GB}
  if [ "$(appliance_status)" != ready ]; then
    printf 'network:\n  listen-address: %s\n  public-address: %s\nlxd:\n  storage-size: %s\n  storage-pool: %s\n' \
      "$LISTEN" "$(public_ip)" "$((size_gb * 1024 * 1024 * 1024))" "$POOL" > /root/scwc-anbox-preseed.yaml
    anbox-cloud-appliance init --preseed < /root/scwc-anbox-preseed.yaml >/var/log/scwc-anbox-init.log 2>&1 \
      || die "initialisation failed: $(tail -1 /var/log/scwc-anbox-init.log)"
  fi
  wait_ready
  echo "initialised: listen $LISTEN, public $(public_ip)"
}

# After a boot the appliance says "ready" before AMS answers, and AMS shows
# a stale "online" node for a second before LXD is back. Only a node status
# that holds across one AMS refresh (15 s) counts in the first minutes.
wait_ready() {
  for _ in $(seq 1 120); do
    if [ "$(appliance_status)" = ready ] && a list >/dev/null 2>&1 && node_online; then
      if [ "$(cut -d. -f1 /proc/uptime)" -ge 240 ]; then return 0; fi
      sleep 17
      node_online && return 0
    fi
    sleep 5
  done
  die "the Anbox Cloud Appliance did not become ready"
}

cmd_wait_image() {
  local image=${1:?image}
  for _ in $(seq 1 180); do
    a image list 2>/dev/null | grep -q "| $image .*| \(available\|active\) " && { echo "image $image is available"; return 0; }
    sleep 10
  done
  die "the Android image $image did not become available"
}

cmd_install_viewer() {
  local version; version=$(appliance_version | sed 's/-.*//')
  [ -f "$WEB/view/index.html" ] || die "the viewer page was not uploaded"
  if [ ! -s "$WEB/view/anbox-stream-sdk.js" ] || ! grep -q "Version: $version" "$WEB/view/anbox-stream-sdk.js"; then
    curl -fsSL -m 120 -o "$WEB/view/anbox-stream-sdk.js.new" "$SDK_URL_BASE/$version/js/anbox-stream-sdk.js" \
      || die "the Anbox Streaming SDK $version could not be downloaded"
    grep -q "Anbox Cloud Streaming SDK" "$WEB/view/anbox-stream-sdk.js.new" || die "the downloaded file is not the Anbox Streaming SDK"
    mv "$WEB/view/anbox-stream-sdk.js.new" "$WEB/view/anbox-stream-sdk.js"
  fi
  chmod -R a+rX "$WEB"
  echo "viewer installed with Anbox Streaming SDK $version (sha256 $(sha256sum "$WEB/view/anbox-stream-sdk.js" | cut -c1-16))"
}

# Bring the appliance in line with the machine it runs on now. Run after
# every boot: first boot, resume, and restore on another machine.
cmd_reconcile() {
  ip -4 -o addr show "$DUMMY" 2>/dev/null | grep -q "$LISTEN" || { systemctl restart systemd-networkd; sleep 3; }
  nft list table ip scwc_anbox >/dev/null 2>&1 || nft -f /etc/nftables.conf
  wait_ready
  local pub; pub=$(public_ip)
  [ -n "$pub" ] || die "this machine has no public address"
  local changed=false
  if ! anbox-cloud-appliance config show 2>/dev/null | grep -q "public_address: $pub\$"; then
    anbox-cloud-appliance config set "network.public_address=$pub" >/dev/null
    changed=true
  fi
  local node; node=$(a node list | awk -F'|' 'NR>3 && NF>5 {gsub(/ /,"",$2); print $2; exit}')
  if ! a node list | awk -F'|' 'NR>3 && NF>5 {gsub(/ /,"",$4); print $4}' | grep -qx "$pub"; then
    a node set "$node" public-address "$pub" >/dev/null
    changed=true
  fi
  ensure_certificate "$pub"
  nginx -t >/dev/null 2>&1 || die "the nginx configuration is invalid"
  systemctl restart nginx
  if [ "$changed" = true ]; then
    snap restart anbox-cloud-appliance.coturn >/dev/null 2>&1 || true
    wait_ready
  fi
  S_PUBLIC_ADDRESS=$pub J_ADDRESS_CHANGED=$changed S_NODE=$node \
  S_CERTIFICATE_SHA256=$(openssl x509 -in "$ETC/tls/server.crt" -noout -fingerprint -sha256 | sed 's/.*=//; s/://g' | tr 'A-F' 'a-f') json
}

# --- validation ----------------------------------------------------------------------

cmd_validate() {
  load_profile
  local checks=()
  add() { checks+=("$(N=$1 OK=$2 D=$3 python3 -c 'import json,os; print(json.dumps({"name": os.environ["N"], "ok": os.environ["OK"]=="true", "detail": os.environ["D"]}))')"); }
  t() { if "$@" >/dev/null 2>&1; then echo true; else echo false; fi; }
  add arm64 "$([ "$(uname -m)" = aarch64 ] && echo true || echo false)" "machine $(uname -m), kernel $(uname -r)"
  # The binder module is loaded on demand: after a boot it is absent until
  # the first Android instance starts. What matters is that it loads.
  grep -q binder /proc/filesystems || modprobe binder_linux >/dev/null 2>&1 || true
  add binder "$(t grep -q binder /proc/filesystems)" "binder filesystem $(grep -q binder /proc/filesystems && echo available || echo 'missing: the binder_linux module does not load')"
  add appliance "$([ "$(appliance_status)" = ready ] && echo true || echo false)" "appliance $(appliance_status), version $(appliance_version)"
  add node_online "$(t node_online)" "LXD node: $(a node list 2>/dev/null | awk -F'|' 'NR>3 && NF>5 {gsub(/ /,"",$5); print $5; exit}')"
  local free; free=$(lxc storage info "$POOL" --bytes 2>/dev/null | tr -d '"' | awk '/space used/{u=$3} /total space/{t=$3} END{printf "%d", t-u}' || echo 0)
  add storage "$([ "${free:-0}" -gt $((DISK_GB * 1024 * 1024 * 1024)) ] && echo true || echo false)" "storage pool $POOL: $(( ${free:-0} / 1073741824 )) GB free, profile needs $DISK_GB GB"
  add image "$(t sh -c "amc image list </dev/null | grep -Eq '\| $IMAGE +\| (available|active) '")" "Android image $IMAGE"
  add network "$(t curl -fsS -m 15 -o /dev/null https://api.snapcraft.io/)" "outbound HTTPS from the host"
  add gateway "$(t sh -c 'anbox-cloud-appliance.gateway status </dev/null | grep -q healthy')" "stream gateway: $(gw status 2>&1 | head -1)"
  add listen_private "$(ss -Hlnt | awk '{print $4}' | grep -E ':(8444|4004|9031|9033|8443|5000)$' | grep -vq "^$LISTEN:" && echo false || echo true)" "management APIs listen on $LISTEN only"
  add turn "$(t sh -c "ss -Hlnu | grep -q '$LISTEN:5349'")" "coturn listens for WebRTC on 5349"
  local pub; pub=$(public_ip)
  add public_https "$(t curl -fsSk -m 15 -o /dev/null "https://$pub/scwc/view/")" "viewer page through the public address $pub"
  add public_gateway "$([ "$(curl -sk -m 15 -o /dev/null -w '%{http_code}' "https://$pub/1.0/sessions")" != 000 ] && echo true || echo false)" "stream gateway API through the public address (answers, needs a token)"
  add sdk "$(t grep -q 'Anbox Cloud Streaming SDK' "$WEB/view/anbox-stream-sdk.js")" "Anbox Streaming SDK next to the viewer"
  add adb_private "$(ss -Hlnt | awk '{print $4}' | grep -Eq '^(0\.0\.0\.0|\*|'"$pub"'):5555$' && echo false || echo true)" "no ADB port is open on a public address"
  printf '{"checks":[%s]}\n' "$(IFS=,; echo "${checks[*]}")"
}

cmd_facts() {
  load_profile
  S_ARCHITECTURE=$(uname -m) S_KERNEL=$(uname -r) S_OS="$(. /etc/os-release; echo "$ID $VERSION_ID")" \
  S_APPLIANCE_VERSION=$(appliance_version) S_SNAP_REVISION=$(snap list anbox-cloud-appliance 2>/dev/null | awk 'NR==2{print $3}') \
  S_ANDROID_IMAGE=$IMAGE S_IMAGE_VERSION=$(a image list 2>/dev/null | awk -F'|' -v n="$IMAGE" '{x=$3; gsub(/ /,"",x)} x==n {v=$5; gsub(/ /,"",v); print v; exit}') \
  S_IMAGES="$(a image list 2>/dev/null | awk -F'|' 'NR>3 && NF>5 {x=$3; s=$4; gsub(/ /,"",x); gsub(/ /,"",s); if (s=="available" || s=="active") printf "%s ", x}')" \
  S_STREAMING_SDK=$(sed -n 's/^ \* Version: //p' "$WEB/view/anbox-stream-sdk.js" 2>/dev/null | head -1) \
  S_LISTEN_ADDRESS=$LISTEN S_PROFILE=$PROFILE_NAME S_BOOT_ID=$(cat /proc/sys/kernel/random/boot_id) \
  S_RENDERER="software (no GPU)" json
}

# Before a snapshot: nothing machine-specific or secret stays in the image.
cmd_seal() {
  for i in $(a list 2>/dev/null | awk -F'|' 'NR>3 && NF>5 {gsub(/ /,"",$2); print $2}'); do a delete -y "$i" >/dev/null 2>&1 || true; done
  for acc in $(gw account list 2>/dev/null | awk -F'|' 'NR>3 && NF>2 {gsub(/ /,"",$2); print $2}'); do gw account delete "$acc" >/dev/null 2>&1 || true; done
  cmd_pro_detach >/dev/null
  rm -f "$ETC/tls/server.key" "$ETC/tls/server.crt" /root/scwc-anbox-preseed.yaml
  rm -rf "$ROOT/apk"/* "$ROOT/out"/*
  : > "$EVENTS" 2>/dev/null || true
  systemctl stop nginx >/dev/null 2>&1 || true
  cloud-init clean --logs --machine-id >/dev/null 2>&1 || true
  sync
  echo "sealed: no Android instance, no gateway account, no Ubuntu Pro attachment, no TLS key, machine identity reset"
}

# --- APKs -----------------------------------------------------------------------------

# Metadata of one APK, or of the base APK of a set, as JSON.
cmd_apk_inspect() {
  local apk=${1:?apk}
  [ -f "$apk" ] || die "$apk does not exist on the instance"
  load_profile
  local badging; badging=$(aapt dump badging "$apk" 2>/dev/null) || die "$apk is not a readable APK"
  BADGING=$badging PROFILE_IMAGE=$IMAGE python3 - <<'PY'
import json, os, re
b = os.environ["BADGING"]
def one(pattern, default=None):
    m = re.search(pattern, b, re.M)
    return m.group(1) if m else default
native = re.search(r"^native-code: (.*)$", b, re.M)
abis = re.findall(r"'([^']+)'", native.group(1)) if native else []
alt = re.search(r"^alt-native-code: (.*)$", b, re.M)
if alt: abis += re.findall(r"'([^']+)'", alt.group(1))
features = re.findall(r"^\s*uses-feature: name='([^']+)'", b, re.M)
optional = re.findall(r"^\s*uses-feature-not-required: name='([^']+)'", b, re.M)
perms = re.findall(r"^uses-permission: name='([^']+)'", b, re.M)
libs = re.findall(r"^uses-library(?:-not-required)?: ?'?([^'\n]+)'?", b, re.M)
image = os.environ["PROFILE_IMAGE"]
m = re.search(r"android(\d+)", image)
android = int(m.group(1)) if m else None
api = {12: 31, 13: 33, 14: 34, 15: 35, 16: 36}.get(android)
min_sdk = one(r"^sdkVersion:'(\d+)'")
arm = [a for a in abis if a in ("arm64-v8a", "armeabi-v7a", "armeabi")]
problems, warnings = [], []
if abis and not arm:
    problems.append("native code only for %s; this device runs arm64-v8a and armeabi-v7a" % ", ".join(abis))
if abis and "arm64-v8a" not in abis and arm:
    warnings.append("no arm64-v8a code: the app runs as 32-bit ARM (%s)" % ", ".join(arm))
if min_sdk and api and int(min_sdk) > api:
    problems.append("needs Android API %s; this image is API %s" % (min_sdk, api))
gms = [p for p in perms if "com.google.android" in p or "com.android.vending" in p]
if gms or any("com.google.android" in l for l in libs):
    warnings.append("uses Google Play services or Play Store permissions (%s); neither is installed, features that need them will fail" % ", ".join(sorted(set(gms))[:4]))
unavailable = {
    "android.hardware.camera": "camera", "android.hardware.camera.any": "camera", "android.hardware.camera.autofocus": "camera",
    "android.hardware.nfc": "NFC", "android.hardware.telephony": "telephony", "android.hardware.bluetooth": "Bluetooth",
    "android.hardware.bluetooth_le": "Bluetooth LE", "android.hardware.location.gps": "GPS", "android.hardware.fingerprint": "fingerprint reader",
    "android.hardware.sensor.accelerometer": "accelerometer", "android.hardware.sensor.gyroscope": "gyroscope",
    "android.hardware.sensor.compass": "compass", "android.hardware.microphone": "microphone", "android.hardware.wifi": "Wi-Fi radio",
    "android.hardware.uwb": "ultra-wideband", "android.hardware.vulkan.level": "hardware Vulkan", "android.hardware.strongbox_keystore": "StrongBox keystore",
}
missing = sorted({unavailable[f] for f in features if f in unavailable})
if missing:
    warnings.append("requires hardware this environment does not have: %s" % ", ".join(missing))
soft = sorted({unavailable[f] for f in optional if f in unavailable})
print(json.dumps({
    "package": one(r"^package: name='([^']+)'"),
    "version_name": one(r"versionName='([^']*)'"),
    "version_code": one(r"versionCode='([^']*)'"),
    "label": one(r"^application-label:'([^']*)'"),
    "min_sdk": int(min_sdk) if min_sdk else None,
    "target_sdk": int(one(r"^targetSdkVersion:'(\d+)'") or 0) or None,
    "launchable_activity": one(r"^launchable-activity: name='([^']+)'"),
    "native_abis": abis,
    "runs_as": "arm64-v8a" if "arm64-v8a" in abis else (arm[0] if arm else ("any (no native code)" if not abis else None)),
    "required_features": features,
    "optional_hardware_missing_here": soft,
    "uses_google_play_services": bool(gms),
    "image_api_level": api,
    "compatible": not problems,
    "problems": problems,
    "warnings": warnings,
}, sort_keys=True))
PY
}

# Unpack a container of APKs (.apks, .xapk): prints the APK paths, one per
# line, the base APK first. OBB files and anything else are left out.
cmd_unpack() {
  local file=${1:?container}; [ -f "$file" ] || die "$file does not exist on the instance"
  local dir="$file.d"; rm -rf "$dir"; mkdir -p "$dir"
  FILE=$file DIR=$dir python3 - <<'PY'
import os, sys, zipfile
src, dst = os.environ["FILE"], os.environ["DIR"]
try:
    z = zipfile.ZipFile(src)
except zipfile.BadZipFile:
    sys.exit("scwc-anbox: %s is not a ZIP archive" % src)
names = [n for n in z.namelist() if n.lower().endswith(".apk") and not n.startswith("/") and ".." not in n.split("/")]
if not names:
    sys.exit("scwc-anbox: %s contains no APK" % src)
out = []
for i, n in enumerate(names):
    target = os.path.join(dst, "%02d-%s" % (i, os.path.basename(n)))
    with z.open(n) as r, open(target, "wb") as w:
        while True:
            chunk = r.read(1 << 20)
            if not chunk:
                break
            w.write(chunk)
    out.append((0 if os.path.basename(n).lower() in ("base.apk", "base-master.apk") else 1, target))
for _, path in sorted(out):
    print(path)
PY
}

app_name_for() { echo "apk-$(echo "$1" | tr '._' '--' | tr 'A-Z' 'a-z' | cut -c1-55)"; }
app_field() { a application list | awk -F'|' -v n="$1" -v c="$2" '{x=$3; gsub(/ /,"",x)} x==n {v=$c; gsub(/^ +| +$/,"",v); print v; exit}'; }

# Create the Anbox application of an APK, or add a version to it.
cmd_app_ensure() {
  local apk=${1:?apk}; load_profile
  local pkg; pkg=$(aapt dump badging "$apk" 2>/dev/null | sed -n "s/^package: name='\([^']*\)'.*/\1/p" | head -1)
  [ -n "$pkg" ] || die "$apk is not a readable APK"
  local name; name=$(app_name_for "$pkg")
  local sum; sum=$(sha256sum "$apk" | cut -c1-64)
  local known="$ETC/state/app-$name.sha256"; mkdir -p "$ETC/state"
  # The appliance snap is strictly confined: it reads packages from $HOME.
  local d=/root/scwc-anbox-app/$name; rm -rf "$d"; mkdir -p "$d"
  cp "$apk" "$d/app.apk"
  # The watchdog ends an instance when another package comes to the front
  # (a permission dialog, a browser, the launcher). A test device must
  # survive that, so it is off.
  cat > "$d/manifest.yaml" <<M
name: $name
image: $IMAGE
resources:
  cpus: $CPUS
  memory: ${MEMORY_GB}GB
  disk-size: ${DISK_GB}GB
watchdog:
  disabled: true
M
  sum=$(cat "$apk" "$d/manifest.yaml" | sha256sum | cut -c1-64)
  local action=unchanged id; id=$(app_field "$name" 2 | tr -d ' ')
  if [ -z "$id" ]; then
    id=$(a application create "$d" | tail -1); action=created
  elif [ "$(cat "$known" 2>/dev/null)" != "$sum" ] || [ "$(app_field "$name" 8)" = error ]; then
    a application update "$id" "$d" >/dev/null; action=updated
  fi
  # An update adds a version that is built in the background while the
  # application itself stays "ready" with its older version: wait for the
  # newest version to be active.
  local latest="" vstatus=""
  for _ in $(seq 1 180); do
    read -r latest vstatus < <(a application show "$id" 2>/dev/null | awk '
      /^versions:/ {f=1; next}
      f && /^  [0-9]+:/ {v=$1; sub(/:/,"",v)}
      f && /^    status:/ {s[v]=$2}
      END {print v, s[v]}') || true
    case "$(app_field "$name" 8)/$vstatus" in
      ready/active) break ;;
      error/*|*/error) die "Anbox could not build the application for $pkg: $(a application show "$id" 2>/dev/null | grep -i -m1 'error' || echo 'see amc application show')" ;;
    esac
    sleep 5
  done
  [ "$vstatus" = active ] || die "the Anbox application for $pkg was not ready after 15 minutes"
  echo "$sum" > "$known"
  rm -rf "$d"
  S_APPLICATION=$name S_APPLICATION_ID=$id S_PACKAGE=$pkg S_ACTION=$action \
  J_VERSION=${latest:-0} json
}

launch_instance() {
  local app=$1 name=$2 version=${3:-}
  load_profile
  local extra=(); [ -n "$version" ] && extra+=(--application-version "$version")
  a launch "$app" --name "$name" --enable-graphics --enable-streaming --devmode \
    --display-size "${STREAM_WIDTH}x${STREAM_HEIGHT}" --display-density "$DENSITY" --fps "$FPS" "${extra[@]}" >/dev/null
}

wait_android() {
  local name=$1
  for _ in $(seq 1 120); do [ "$(inst_status "$name")" = running ] && break; [ "$(inst_status "$name")" = error ] && die "the Android instance $name failed: $(a show "$name" | sed -n 's/^error_message: //p')"; sleep 3; done
  [ "$(inst_status "$name")" = running ] || die "the Android instance $name is $(inst_status "$name"), not running"
  for _ in $(seq 1 90); do [ "$(ash "$name" getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] && return 0; sleep 2; done
  die "Android did not finish booting in $name"
}

session_of() { a show "$1" 2>/dev/null | sed -n 's/^- session=//p' | head -1; }
top_activity() { ash "$1" dumpsys activity activities 2>/dev/null | sed -n 's/.*topResumedActivity=.* \([^ ]*\/[^ ]*\) .*/\1/p' | head -1; }

# Run an APK: `run <instance name> <clean|keep> <apk> [more split apks...]`
cmd_run() {
  local name=${1:?instance name} state=${2:?clean or keep}; shift 2
  local apk=${1:?apk}; local splits=$#
  load_profile; wait_ready
  local pkg; pkg=$(aapt dump badging "$apk" 2>/dev/null | sed -n "s/^package: name='\([^']*\)'.*/\1/p" | head -1)
  [ -n "$pkg" ] || die "$apk is not a readable APK"
  local t0; t0=$(date +%s)
  local mode=application appinfo='{}' current; current=$(inst_status "$name")
  if [ "$state" = keep ] && [ -n "$current" ]; then
    # Persistent state: the same Android instance, the APK replaced in it.
    mode=replace-in-place
    [ "$current" = running ] || a start -y -t 180s "$name" >/dev/null
    wait_android "$name"
    install_into "$name" "$@"
  elif [ "$splits" -gt 1 ]; then
    # Split APKs cannot be an Anbox application package (one app.apk):
    # a device instance is launched and the set is installed in it.
    mode=split-install
    [ -n "$current" ] && a delete -y "$name" >/dev/null
    ensure_device_application
    launch_instance "$DEVICE_APP" "$name"
    wait_android "$name"
    install_into "$name" "$@"
  else
    mode=application
    appinfo=$(cmd_app_ensure "$apk")
    local app; app=$(echo "$appinfo" | python3 -c 'import json,sys; print(json.load(sys.stdin)["application"])')
    [ -n "$current" ] && a delete -y "$name" >/dev/null
    launch_instance "$app" "$name"
    wait_android "$name"
  fi
  local t_ready; t_ready=$(date +%s)
  # Start the app (an application instance starts it by itself; this also
  # brings it to the front after an in-place replacement).
  # The package manager answers a little after Android reports its boot.
  local act=""
  for _ in $(seq 1 40); do
    act=$(ash "$name" cmd package resolve-activity --brief -c android.intent.category.LAUNCHER "$pkg" 2>/dev/null | tr -d '\r' | tail -1 || true)
    case "$act" in */*) break ;; *) act=""; sleep 2 ;; esac
  done
  [ -n "$act" ] && { ash "$name" am start -W -n "$act" >/dev/null 2>&1 || true; }
  local fg=false
  for _ in $(seq 1 30); do case "$(top_activity "$name")" in "$pkg"/*) fg=true; break ;; esac; sleep 1; done
  local t_app; t_app=$(date +%s)
  echo "$name" > "$ETC/state/current-instance"; echo "$pkg" > "$ETC/state/current-package"
  S_INSTANCE=$name S_PACKAGE=$pkg S_MODE=$mode S_STATE=$state S_ACTIVITY=$act J_IN_FOREGROUND=$fg \
  S_SESSION=$(session_of "$name") J_APPLICATION="$appinfo" S_TOP_ACTIVITY=$(top_activity "$name" || true) \
  S_PID=$(ash "$name" pidof "$pkg" 2>/dev/null | tr -d '\r' || true) \
  J_CRASHES=$(ash "$name" logcat -d -b crash 2>/dev/null | grep -c "Process: $pkg" || true) \
  J_SECONDS_TO_ANDROID=$((t_ready - t0)) J_SECONDS_TO_APP=$((t_app - t0)) \
  S_DISPLAY="${STREAM_WIDTH}x${STREAM_HEIGHT}@${DENSITY}dpi ${FPS}fps" json
}

DEVICE_APP=scwc-device
ensure_device_application() {
  [ "$(app_field "$DEVICE_APP" 8)" = ready ] && return 0
  if [ -z "$(app_field "$DEVICE_APP" 2 | tr -d ' ')" ]; then
    local d=/root/scwc-anbox-app/$DEVICE_APP; rm -rf "$d"; mkdir -p "$d"
    cat > "$d/manifest.yaml" <<M
name: $DEVICE_APP
image: $IMAGE
resources:
  cpus: $CPUS
  memory: ${MEMORY_GB}GB
  disk-size: ${DISK_GB}GB
M
    a application create "$d" >/dev/null; rm -rf "$d"
  fi
  for _ in $(seq 1 180); do [ "$(app_field "$DEVICE_APP" 8)" = ready ] && return 0; sleep 5; done
  die "the device application was not ready after 15 minutes"
}

# Install one APK, or a set of split APKs, into a running instance.
install_into() {
  local name=$1; shift
  local n=0 out
  if [ "$#" -eq 1 ]; then
    command amc exec "$name" -- anbox-shell sh -c 'cat > /data/local/tmp/scwc-0.apk' < "$1"
    out=$(ash "$name" pm install -r -g /data/local/tmp/scwc-0.apk 2>&1 | tr -d '\r' || true)
  else
    local sid; sid=$(ash "$name" pm install-create -r -g | tr -d '\r' | sed -n 's/.*\[\([0-9]*\)\].*/\1/p')
    [ -n "$sid" ] || die "the install session could not be created"
    for f in "$@"; do
      command amc exec "$name" -- anbox-shell sh -c "cat > /data/local/tmp/scwc-$n.apk" < "$f"
      ash "$name" pm install-write "$sid" "split$n" "/data/local/tmp/scwc-$n.apk" >/dev/null
      n=$((n + 1))
    done
    out=$(ash "$name" pm install-commit "$sid" 2>&1 | tr -d '\r' || true)
  fi
  ash "$name" sh -c 'rm -f /data/local/tmp/scwc-*.apk' || true
  echo "$out" | grep -q Success || die "installation failed: $out"
}

current() { cat "$ETC/state/current-instance" 2>/dev/null || die "no Android instance was started by `anbox run` yet"; }

# A browser session: a gateway token that expires, and the session to join.
cmd_session() {
  local minutes=${1:-120}; local name; name=$(current)
  [ "$(inst_status "$name")" = running ] || die "the Android instance $name is $(inst_status "$name"), not running"
  local session; session=$(session_of "$name")
  [ -n "$session" ] || die "the Android instance $name has no streaming session"
  local account="scwc-$(date +%s)-$RANDOM"
  local token; token=$(gw account create "$account" --expiration "${minutes}m" 2>/dev/null | tail -1)
  [ -n "$token" ] || die "the stream gateway did not issue a token"
  S_SESSION=$session S_TOKEN=$token S_ACCOUNT=$account J_EXPIRES_MINUTES=$minutes S_INSTANCE=$name \
  S_PUBLIC_ADDRESS=$(public_ip) S_PACKAGE=$(cat "$ETC/state/current-package" 2>/dev/null || true) json
}

cmd_status() {
  local name; name=$(cat "$ETC/state/current-instance" 2>/dev/null || true)
  local pkg; pkg=$(cat "$ETC/state/current-package" 2>/dev/null || true)
  local st=""; [ -n "$name" ] && st=$(inst_status "$name")
  S_APPLIANCE=$(appliance_status) S_APPLIANCE_VERSION=$(appliance_version) S_PUBLIC_ADDRESS=$(public_ip) \
  S_INSTANCE=$name S_INSTANCE_STATUS=$st S_PACKAGE=$pkg \
  S_SESSION=$([ "$st" = running ] && session_of "$name" || true) \
  S_TOP_ACTIVITY=$([ "$st" = running ] && top_activity "$name" || true) \
  S_APPLICATIONS="$(a application list 2>/dev/null | awk -F'|' 'NR>3 && NF>7 {n=$3; s=$8; gsub(/ /,"",n); gsub(/ /,"",s); printf "%s(%s) ", n, s}')" \
  S_LAST_BROWSER_EVENTS="$(tail -5 "$EVENTS" 2>/dev/null | awk '{print $1, $2, $4}' | tr '\n' ';')" \
  J_UPTIME_SECONDS=$(cut -d. -f1 /proc/uptime) \
  J_PRO_ATTACHED=$(pro api u.pro.status.is_attached.v1 2>/dev/null | grep -q '"is_attached": true' && echo true || echo false) json
}

# Browser events since a given time: has a browser received video?
cmd_events() { tail -50 "$EVENTS" 2>/dev/null || true; }

cmd_logs() {
  local name; name=$(current); local pkg=${1:-$(cat "$ETC/state/current-package" 2>/dev/null || true)}
  local pid=""; [ -n "$pkg" ] && pid=$(ash "$name" pidof "$pkg" 2>/dev/null | tr -d '\r' || true)
  if [ -n "$pid" ]; then ash "$name" logcat -d -t 500 --pid "$pid"; else ash "$name" logcat -d -b crash -t 100; ash "$name" logcat -d -t 200; fi
}

cmd_screenshot() {
  local name; name=$(current); local file=${1:-$ROOT/out/screenshot.png}
  command amc exec "$name" -- anbox-shell screencap -p </dev/null > "$file"
  [ "$(head -c 4 "$file" | tail -c 3)" = PNG ] || die "the screenshot is not a PNG"
  echo "$file"
}

# Real ADB, never exposed: `amc connect` bridges the instance to this
# machine only, adb runs here, and the bridge is closed afterwards.
cmd_adb() {
  local name; name=$(current)
  # Globals: the EXIT trap runs after this function's locals are gone.
  ADB_LOG=$(mktemp)
  command amc connect "$name" -k </dev/null >"$ADB_LOG" 2>&1 &
  ADB_BRIDGE=$!
  trap 'kill "$ADB_BRIDGE" 2>/dev/null || true; adb kill-server >/dev/null 2>&1 || true; rm -f "$ADB_LOG"' EXIT
  local addr=""
  for _ in $(seq 1 30); do
    addr=$(sed -n 's/.*adb connect \([0-9a-zA-Z.:]*\).*/\1/p' "$ADB_LOG" | head -1)
    [ -n "$addr" ] && break
    kill -0 "$ADB_BRIDGE" 2>/dev/null || die "the ADB bridge stopped: $(tail -1 "$ADB_LOG")"
    sleep 1
  done
  [ -n "$addr" ] || die "the ADB bridge gave no address: $(tail -1 "$ADB_LOG")"
  adb connect "$addr" >/dev/null 2>&1
  for _ in $(seq 1 15); do adb -s "$addr" get-state 2>/dev/null | grep -q device && break; sleep 1; done
  adb -s "$addr" "$@"
}

cmd_stop() {
  for i in $(a list 2>/dev/null | awk -F'|' 'NR>3 && NF>5 {s=$6; gsub(/ /,"",s); gsub(/ /,"",$3); if (s=="running") print $3}'); do a stop "$i" >/dev/null 2>&1 || true; done
  for acc in $(gw account list 2>/dev/null | awk -F'|' 'NR>3 && NF>2 {gsub(/ /,"",$2); if ($2 ~ /^scwc-/) print $2}'); do gw account delete "$acc" >/dev/null 2>&1 || true; done
  echo "stopped"
}

case "${1:-}" in
  host-setup) cmd_host_setup ;;
  pro-attach) cmd_pro_attach ;;
  pro-detach) cmd_pro_detach ;;
  install) cmd_install ;;
  init) shift; cmd_init "$@" ;;
  wait-image) shift; cmd_wait_image "$@" ;;
  install-viewer) cmd_install_viewer ;;
  reconcile) cmd_reconcile ;;
  validate) cmd_validate ;;
  facts) cmd_facts ;;
  seal) cmd_seal ;;
  apk-inspect) shift; cmd_apk_inspect "$@" ;;
  unpack) shift; cmd_unpack "$@" ;;
  run) shift; cmd_run "$@" ;;
  session) shift; cmd_session "$@" ;;
  status) cmd_status ;;
  events) cmd_events ;;
  logs) shift; cmd_logs "$@" ;;
  screenshot) shift; cmd_screenshot "$@" ;;
  adb) shift; cmd_adb "$@" ;;
  stop) cmd_stop ;;
  *) die "unknown command: ${1:-}" ;;
esac
