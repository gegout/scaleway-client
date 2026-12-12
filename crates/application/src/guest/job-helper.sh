#!/bin/bash
# scaleway-client guest job helper, version 1.
#
# Fixed text, uploaded unchanged by the client. It is called as
#   bash scwc-job-helper.sh <verb> <job-uuid> [numbers...]
# Every argument is validated by the client and checked again here. User
# scripts, argument vectors, environment values and working directories
# are files in the job directory; they are data and are never evaluated
# as shell text by this helper.
#
# Exit codes: 0 done, 3 no such job, 64 bad arguments, 65 refused in the
# current state, 66 guest setup failure.
set -u
umask 022
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH

base=/var/lib/scaleway-client/jobs
self=/var/lib/scaleway-client/scwc-job-helper.sh
unit_dir=/etc/systemd/system

verb="${1:-}"
id="${2:-}"

is_number() {
  case "$1" in
    '' | *[!0-9]*) return 1 ;;
  esac
  [ "${#1}" -le 12 ]
}

case "$id" in
  *[!0-9a-f-]*) echo "invalid job id" >&2; exit 64 ;;
  ????????-????-????-????-????????????) ;;
  *) echo "invalid job id" >&2; exit 64 ;;
esac

dir="$base/$id"
unit="scwc-job-$id.service"

read_number() {
  # Print the number stored in file $1, or nothing.
  local value=""
  if [ -f "$1" ]; then
    IFS= read -r value < "$1" || true
  fi
  if is_number "$value"; then
    printf '%s' "$value"
  fi
}

boot_id() {
  cat /proc/sys/kernel/random/boot_id 2>/dev/null || echo unknown
}

# The runner of a detached job is alive when its recorded PID still runs
# this helper for this job, in the boot that started it.
runner_pid() {
  local pid
  pid="$(read_number "$dir/pid")"
  [ -n "$pid" ] || return 1
  [ "$(cat "$dir/boot" 2>/dev/null)" = "$(boot_id)" ] || return 1
  [ -r "/proc/$pid/cmdline" ] || return 1
  tr '\0' ' ' < "/proc/$pid/cmdline" | grep -q -- "run $id" || return 1
  printf '%s' "$pid"
}

is_alive() {
  if [ -e "$dir/persistent" ]; then
    systemctl is-active --quiet "$unit"
  else
    runner_pid > /dev/null
  fi
}

case "$verb" in
  start)
    timeout_secs="${3:-}"
    run_as="${4:-}"
    persistent="${5:-}"
    is_number "$timeout_secs" || { echo "invalid timeout" >&2; exit 64; }
    case "$run_as" in
      '' | -* | *[!A-Za-z0-9._-]*) echo "invalid user" >&2; exit 64 ;;
    esac
    case "$persistent" in
      0 | 1) ;;
      *) echo "invalid persistent flag" >&2; exit 64 ;;
    esac
    [ -d "$dir" ] || { echo "job directory is missing" >&2; exit 66; }
    [ -f "$dir/script" ] || [ -f "$dir/argv" ] || { echo "job has nothing to run" >&2; exit 66; }
    [ ! -e "$dir/started" ] || { echo "job was already started" >&2; exit 65; }
    chmod 0755 "$dir" || exit 66
    printf '%s\n' "$timeout_secs" > "$dir/timeout" || exit 66
    printf '%s\n' "$run_as" > "$dir/user" || exit 66
    : > "$dir/log" || exit 66
    chmod 0640 "$dir/log"
    date +%s > "$dir/started"
    if [ "$persistent" = 1 ]; then
      : > "$dir/persistent"
      printf '%s\n' \
        "[Unit]" \
        "Description=scaleway-client job $id" \
        "After=network-online.target" \
        "Wants=network-online.target" \
        "" \
        "[Service]" \
        "Type=simple" \
        "ExecStart=/bin/bash $self run $id" \
        "Restart=on-failure" \
        "RestartSec=5" \
        "RestartPreventExitStatus=124" \
        "KillMode=control-group" \
        "TimeoutStopSec=15" \
        "" \
        "[Install]" \
        "WantedBy=multi-user.target" \
        > "$unit_dir/$unit" || exit 66
      systemctl daemon-reload || exit 66
      systemctl enable --now "$unit" > /dev/null 2>&1 || {
        echo "systemd could not start $unit" >&2
        exit 66
      }
    else
      setsid nohup /bin/bash "$self" run "$id" < /dev/null > /dev/null 2>&1 &
    fi
    # Wait until the runner has recorded its PID, so that a status read
    # right after the start sees a running job.
    n=0
    while [ ! -s "$dir/pid" ] && [ ! -e "$dir/exit" ] && [ "$n" -lt 50 ]; do
      sleep 0.1
      n=$((n + 1))
    done
    echo "started=1"
    ;;

  run)
    # The detached runner. Started by `start` or by the systemd unit.
    cd "$dir" || exit 66
    [ ! -e cancelled ] || exit 0
    # A job that already succeeded is not run again after a reboot.
    if [ "$(read_number exit)" = 0 ]; then exit 0; fi
    rm -f exit finished
    boot_id > boot
    echo "$$" > pid

    if [ -f env ]; then
      # NAME=VALUE lines. The value is exported as it is, never evaluated.
      while IFS= read -r line || [ -n "$line" ]; do
        [ -n "$line" ] || continue
        export "$line"
      done < env
      # A detached job needs the file once. A unit needs it at each restart.
      [ -e persistent ] || rm -f env
    fi

    wd=/
    if [ -f cwd ]; then
      IFS= read -r wd < cwd || true
    fi
    timeout_secs="$(read_number timeout)"
    run_as=root
    if [ -f user ]; then
      IFS= read -r run_as < user || true
    fi
    case "$run_as" in
      '' | -* | *[!A-Za-z0-9._-]*) run_as=root ;;
    esac

    cmd=()
    if [ -n "$timeout_secs" ] && [ "$timeout_secs" -gt 0 ]; then
      cmd+=(timeout --signal=TERM --kill-after=10 "$timeout_secs")
    fi
    if [ "$run_as" != root ]; then
      cmd+=(runuser -u "$run_as" --)
    fi
    if [ -f argv ]; then
      # NUL-separated argument vector: executed, never parsed as shell.
      mapfile -d '' -t args < argv
      [ "${#args[@]}" -gt 0 ] || { echo "empty argument vector" >> log; args=(false); }
      cmd+=("${args[@]}")
      input=/dev/null
    else
      # The user script is read by bash from its standard input.
      cmd+=(/bin/bash -s)
      input="$dir/script"
    fi

    (
      cd -- "$wd" || exit 126
      exec "${cmd[@]}"
    ) >> "$dir/log" 2>&1 < "$input" &
    child=$!
    wait "$child"
    code=$?
    date +%s > "$dir/finished"
    printf '%s\n' "$code" > "$dir/exit.tmp" && mv -f "$dir/exit.tmp" "$dir/exit"
    exit "$code"
    ;;

  status)
    [ -d "$dir" ] || { echo "exists=0"; exit 3; }
    echo "exists=1"
    if [ -e "$dir/persistent" ]; then echo "persistent=1"; else echo "persistent=0"; fi
    if [ -e "$dir/cancelled" ]; then echo "cancelled=1"; else echo "cancelled=0"; fi
    if is_alive; then echo "alive=1"; else echo "alive=0"; fi
    for key in started finished exit timeout; do
      value="$(read_number "$dir/$key")"
      [ -z "$value" ] || echo "$key=$value"
    done
    ;;

  logs)
    offset="${3:-}"
    max="${4:-}"
    max_lines="${5:-}"
    is_number "$max" || { echo "invalid size" >&2; exit 64; }
    is_number "$max_lines" || { echo "invalid line count" >&2; exit 64; }
    [ -d "$dir" ] || { echo "exists=0"; exit 3; }
    size=0
    if [ -f "$dir/log" ]; then size="$(stat -c %s "$dir/log")"; fi
    if [ "$offset" = tail ]; then
      offset=$((size > max ? size - max : 0))
    else
      is_number "$offset" || { echo "invalid offset" >&2; exit 64; }
    fi
    if [ "$offset" -gt "$size" ]; then offset="$size"; fi
    chunk="$dir/.chunk.$$"
    : > "$chunk"
    if [ -f "$dir/log" ] && [ "$max" -gt 0 ] && [ "$max_lines" -gt 0 ]; then
      tail -c "+$((offset + 1))" "$dir/log" | head -c "$max" | head -n "$max_lines" > "$chunk"
    fi
    count="$(stat -c %s "$chunk")"
    # One header line, then exactly `count` bytes of the log.
    echo "size=$size offset=$offset count=$count"
    cat "$chunk"
    rm -f -- "${chunk:?}"
    ;;

  cancel)
    grace="${3:-}"
    is_number "$grace" || { echo "invalid grace period" >&2; exit 64; }
    [ -d "$dir" ] || { echo "exists=0"; exit 3; }
    if [ -e "$dir/exit" ] && ! is_alive; then
      echo "cancelled=0"
      exit 0
    fi
    : > "$dir/cancelled"
    if [ -e "$dir/persistent" ]; then
      systemctl disable --now "$unit" > /dev/null 2>&1
    elif pid="$(runner_pid)"; then
      # TERM to the process group and to the whole session (`timeout`
      # places its child in another group), then KILL after the grace period.
      kill -TERM -- "-$pid" 2> /dev/null
      pkill -TERM -s "$pid" 2> /dev/null
      n=0
      while [ "$n" -lt "$grace" ] && pgrep -s "$pid" > /dev/null 2>&1; do
        sleep 1
        n=$((n + 1))
      done
      kill -KILL -- "-$pid" 2> /dev/null
      pkill -KILL -s "$pid" 2> /dev/null
    fi
    [ -e "$dir/finished" ] || date +%s > "$dir/finished"
    echo "cancelled=1"
    ;;

  remove)
    [ -d "$dir" ] || { echo "removed=0"; exit 0; }
    if is_alive; then
      echo "job is still running; cancel it first" >&2
      exit 65
    fi
    if [ -e "$dir/persistent" ] || [ -e "$unit_dir/$unit" ]; then
      systemctl disable --now "$unit" > /dev/null 2>&1
      rm -f -- "${unit_dir:?}/${unit:?}"
      systemctl daemon-reload
    fi
    # The directory is the fixed base plus a validated UUID.
    rm -rf -- "${base:?}/${id:?}"
    echo "removed=1"
    ;;

  *)
    echo "unknown verb" >&2
    exit 64
    ;;
esac
