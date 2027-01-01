#!/bin/sh
set -eu

REPOSITORY="${NANOCTL_REPOSITORY:-extoci/nanoctl}"
VERSION="${NANOCTL_VERSION:-latest}"

fail() {
  printf 'nanoctl installer: %s\n' "$*" >&2
  exit 1
}

# The app shows these while it updates.
step() {
  [ "${NANOCTL_UPDATE:-}" != 1 ] || printf 'nanoctl installer: %s\n' "$1" >&2
}

[ "$(id -u)" -ne 0 ] || fail "run this as the desktop user, not root"
command -v uname >/dev/null 2>&1 || fail "uname is required"

case "$(uname -s):$(uname -m)" in
  Linux:x86_64|Linux:amd64)
    platform=linux
    target=linux-x64
    ;;
  Linux:aarch64|Linux:arm64)
    platform=linux
    target=linux-arm64
    ;;
  Darwin:arm64|Darwin:aarch64)
    platform=macos
    target=macos-arm64
    ;;
  Darwin:x86_64) fail "nanoctl needs a Mac with Apple silicon" ;;
  *) fail "unsupported platform: $(uname -s) $(uname -m)" ;;
esac

if [ "$VERSION" = latest ]; then
  base_url="https://github.com/$REPOSITORY/releases/latest/download"
else
  base_url="https://github.com/$REPOSITORY/releases/download/$VERSION"
fi

temporary="$(mktemp -d 2>/dev/null || mktemp -d -t nanoctl)"
staging=
app_staging=
lock=
rollback=0
cleanup() {
  status=$?
  trap '' HUP INT TERM
  if [ "$status" -ne 0 ] && [ "$rollback" -eq 1 ]; then
    if restore_install; then
      printf 'nanoctl installer: rolled back the failed installation\n' >&2
    else
      printf 'nanoctl installer: rollback incomplete; remaining files are in %s\n' "$staging" >&2
      staging=
      app_staging=
    fi
  fi
  if [ -n "$app_staging" ]; then
    rm -rf "$app_staging" || status=1
  fi
  if [ -n "$staging" ]; then
    rm -rf "$staging" || status=1
  fi
  rm -rf "$temporary" || status=1
  if [ -n "$lock" ]; then
    rmdir "$lock" || status=1
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# On a Mac the release is one app with the host inside. The command is a link into it.
app=
if [ -n "${NANOCTL_BINARY:-}" ] && [ -d "$NANOCTL_BINARY" ]; then
  app="$NANOCTL_BINARY"
elif [ -n "${NANOCTL_BINARY:-}" ]; then
  [ -x "$NANOCTL_BINARY" ] || fail "NANOCTL_BINARY is not executable: $NANOCTL_BINARY"
  cp "$NANOCTL_BINARY" "$temporary/nanoctl"
else
  command -v curl >/dev/null 2>&1 || fail "curl is required"
  asset="nanoctl-$target"
  [ "$platform" != macos ] || asset="$asset.zip"
  printf 'Downloading nanoctl for %s...\n' "$target"
  curl -fL --proto '=https' --tlsv1.2 "$base_url/$asset" -o "$temporary/nanoctl"
  curl -fL --proto '=https' --tlsv1.2 "$base_url/$asset.sha256" -o "$temporary/nanoctl.sha256"

  step checking
  expected="$(awk '{print $1}' "$temporary/nanoctl.sha256")"
  case "$expected" in
    *[!0-9a-fA-F]*|'') fail "release checksum is invalid" ;;
  esac
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$temporary/nanoctl" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$temporary/nanoctl" | awk '{print $1}')"
  elif command -v openssl >/dev/null 2>&1; then
    actual="$(openssl dgst -sha256 "$temporary/nanoctl" | awk '{print $NF}')"
  else
    fail "sha256sum, shasum, or openssl is required"
  fi
  [ "$expected" = "$actual" ] || fail "release checksum did not match"
  if [ "$platform" = macos ]; then
    ditto -x -k "$temporary/nanoctl" "$temporary/release" || fail "release archive is damaged"
    app="$temporary/release/nanoctl.app"
    # Older releases spell it with a capital.
    [ -d "$app" ] || app="$temporary/release/Nanoctl.app"
  fi
fi
if [ -n "$app" ]; then
  for program in nanoctl nanoctl-app; do
    binary="$app/Contents/MacOS/$program"
    [ -f "$binary" ] && [ -x "$binary" ] || fail "the app lacks an executable $program"
  done
fi
install_dir="$HOME/.local/bin"
binary_path="$install_dir/nanoctl"
mkdir -p "$install_dir"
staging="$(mktemp -d "$install_dir/.nanoctl.install.XXXXXX")"
candidate="$staging/nanoctl"
if [ -n "$app" ]; then
  app_root="${NANOCTL_APP_DIR:-/Applications}"
  if [ -z "${NANOCTL_APP_DIR:-}" ] && [ ! -w "$app_root" ]; then
    app_root="$HOME/Applications"
  fi
  mkdir -p "$app_root"
  app_path="$app_root/nanoctl.app"
  installed_app="$app_path"
  # Most Macs treat both spellings as one file. The rest would keep the old app.
  [ -e "$app_path" ] || [ ! -e "$app_root/Nanoctl.app" ] || installed_app="$app_root/Nanoctl.app"
  # Copied next to its place first, so that swapping it is a rename.
  app_staging="$(mktemp -d "$app_root/.nanoctl.install.XXXXXX")"
  cp -Rp "$app" "$app_staging/nanoctl.app"
  # The user has already agreed to open a downloaded app when it gets here.
  xattr -dr com.apple.quarantine "$app_staging/nanoctl.app" 2>/dev/null || true
  candidate="$app_staging/nanoctl.app/Contents/MacOS/nanoctl"
else
  cp "$temporary/nanoctl" "$candidate"
  chmod 755 "$candidate"
fi
candidate_version="$("$candidate" --version)" || fail "candidate binary could not run"
if [ -n "$app" ] && [ "$VERSION" != latest ]; then
  [ "$candidate_version" = "nanoctl ${VERSION#v}" ] || fail "downloaded app does not match $VERSION"
fi

config_output="$("$candidate" paths)" || fail "candidate could not report its configuration path"
case "$config_output" in
  *'
'*) fail "candidate returned an invalid configuration path" ;;
  config=/?*) config_path="${config_output#config=}" ;;
  *) fail "candidate returned an invalid configuration path" ;;
esac

lock_path="$install_dir/.nanoctl.install.lock"
interrupted=0
trap 'interrupted=1' HUP INT TERM
if mkdir "$lock_path" 2>/dev/null; then
  lock="$lock_path"
elif [ -d "$lock_path" ]; then
  fail "another installation may be running; remove $lock_path only if no installer is running"
else
  fail "cannot create installation lock: $lock_path"
fi
trap 'exit 1' HUP INT TERM
[ "$interrupted" -eq 0 ] || exit 1

step installing
"$candidate" config >/dev/null || fail "candidate configuration is invalid"
(umask 077; mkdir -p "${config_path%/*}")

launchd_pid() {
  awk '$1 == "pid" && $2 == "=" && $3 ~ /^[1-9][0-9]*$/ { print $3; exit }'
}

service_was_running=0
launchd_was_loaded=0
if [ "$platform" = linux ]; then
  command -v systemctl >/dev/null 2>&1 || fail "systemd is required on Linux"
  systemctl --user show-environment >/dev/null || fail "cannot connect to the systemd user manager"
  service_path="$HOME/.config/systemd/user/nanoctl.service"
  case "$(systemctl --user is-active nanoctl.service || true)" in
    active|activating|reloading) service_was_running=1 ;;
  esac
  cat >"$staging/service" <<EOF
[Unit]
Description=nanoctl remote desktop agent
After=network-online.target graphical-session.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=$binary_path run
Restart=on-failure
RestartSec=5s
NoNewPrivileges=true
PrivateTmp=true
UMask=0077

[Install]
WantedBy=default.target
EOF
else
  service_domain="gui/$(id -u)"
  service_target="$service_domain/dev.nanoctl.agent"
  service_path="$HOME/Library/LaunchAgents/dev.nanoctl.agent.plist"
  launchctl print "$service_domain" >/dev/null || fail "cannot connect to the launchd user domain"
  if job="$(launchctl print "$service_target" 2>/dev/null)"; then
    [ -f "$service_path" ] || fail "existing launchd service has no installer-managed plist"
    launchd_was_loaded=1
    if [ -n "$(printf '%s\n' "$job" | launchd_pid)" ]; then
      service_was_running=1
    fi
  fi
  escaped_binary="$(printf '%s' "$binary_path" | sed 's/&/\\&amp;/g; s/</\\&lt;/g; s/>/\\&gt;/g')"
  cat >"$staging/service" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>dev.nanoctl.agent</string>
  <key>ProgramArguments</key>
  <array><string>$escaped_binary</string><string>run</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>ThrottleInterval</key><integer>5</integer>
</dict>
</plist>
EOF
  chmod 600 "$staging/service"
fi

path_exists() {
  [ -e "$1" ] || [ -L "$1" ]
}

restore_path() {
  if path_exists "$1"; then
    mv -f "$1" "$2"
  else
    rm -f "$2"
  fi
}

# launchd can return before the old host is gone, and refuses a new one until then.
stop_launchd() {
  launchctl bootout "$service_target" || :
  for attempt in 1 2 3 4 5 6 7 8 9 10; do
    launchctl print "$service_target" >/dev/null 2>&1 || return 0
    sleep 1
  done
  return 1
}

start_launchd() {
  for attempt in 1 2 3; do
    launchctl bootstrap "$service_domain" "$service_path" && return 0
    sleep 1
  done
  return 1
}

restore_install() {
  result=0
  if [ "$start_attempted" -eq 1 ]; then
    if [ "$platform" = linux ]; then
      systemctl --user stop nanoctl.service || result=1
    elif launchctl print "$service_target" >/dev/null 2>&1; then
      stop_launchd || result=1
    fi
  fi
  if [ "$enable_attempted" -eq 1 ]; then
    systemctl --user disable nanoctl.service || result=1
  fi
  if [ "$files_changed" -eq 1 ]; then
    if [ -n "$app" ]; then
      # Both renames stay on the same volume. If the candidate is still
      # staged, the app at the destination is not ours to remove.
      if ! path_exists "$app_staging/nanoctl.app" && path_exists "$app_path"; then
        mv "$app_path" "$app_staging/nanoctl.app" || result=1
      fi
      if path_exists "$app_staging/previous"; then
        if path_exists "$app_path"; then
          result=1
        else
          mv "$app_staging/previous" "$installed_app" || result=1
        fi
      fi
    fi
    restore_path "$staging/previous-binary" "$binary_path" || result=1
    restore_path "$staging/previous-service" "$service_path" || result=1
    if [ "$platform" = linux ]; then
      systemctl --user daemon-reload || result=1
    fi
  fi
  if [ "$result" -eq 0 ] && [ "$service_was_running" -eq 1 ]; then
    if [ "$platform" = linux ]; then
      systemctl --user start nanoctl.service || result=1
    elif ! launchctl print "$service_target" >/dev/null 2>&1; then
      start_launchd || result=1
    fi
  fi
  return "$result"
}

service_pid() {
  if [ "$platform" = linux ]; then
    systemctl --user show --property=MainPID --value nanoctl.service
  else
    job="$(launchctl print "$service_target")" || return 1
    printf '%s\n' "$job" | launchd_pid
  fi
}

wait_for_service() {
  # Check the same process survives startup; a restart policy can mask a crash.
  for attempt in 1 2 3; do
    pid="$(service_pid)" || return 1
    case "$pid" in
      ''|0|*[!0-9]*)
        if [ "$attempt" -lt 3 ]; then
          sleep 1 || return 1
        fi
        ;;
      *)
        sleep 2 || return 1
        current_pid="$(service_pid)" || return 1
        [ "$current_pid" = "$pid" ]
        return "$?"
        ;;
    esac
  done
  return 1
}

mkdir -p "${service_path%/*}"
for path in "$binary_path" "$service_path"; do
  [ ! -d "$path" ] || fail "expected a file, found a directory: $path"
done
if path_exists "$binary_path"; then
  cp -pP "$binary_path" "$staging/previous-binary"
fi
if path_exists "$service_path"; then
  cp -pP "$service_path" "$staging/previous-service"
fi

# Updating the app must not start sharing a computer that was not shared.
leave_stopped=0
if [ "${NANOCTL_UPDATE:-}" = 1 ] && [ "$service_was_running" -eq 0 ] &&
  [ "$launchd_was_loaded" -eq 0 ] && ! path_exists "$service_path"; then
  leave_stopped=1
fi

files_changed=0
start_attempted=0
enable_attempted=0
rollback=1
if [ "$platform" = linux ]; then
  if [ "$service_was_running" -eq 1 ] || path_exists "$service_path"; then
    systemctl --user stop nanoctl.service
  fi
elif [ "$launchd_was_loaded" -eq 1 ]; then
  stop_launchd || fail "the running nanoctl did not stop"
fi

files_changed=1
if [ -n "$app" ]; then
  if path_exists "$installed_app"; then
    [ -d "$installed_app" ] || fail "expected an app directory at $installed_app"
    mv "$installed_app" "$app_staging/previous" ||
      fail "macOS did not let nanoctl replace itself. Allow it in System Settings, Privacy & Security, App Management, then update again"
  fi
  mv "$app_staging/nanoctl.app" "$app_path"
  ln -s "$app_path/Contents/MacOS/nanoctl" "$staging/link"
  mv -f "$staging/link" "$binary_path"
else
  mv -f "$candidate" "$binary_path"
fi
if [ "$leave_stopped" -eq 1 ]; then
  "$binary_path" config >/dev/null || fail "installed nanoctl could not run"
  rollback=0
  printf '\nnanoctl is installed. This computer is not shared.\n'
  exit 0
fi
step starting
mv -f "$staging/service" "$service_path"
if [ "$platform" = linux ]; then
  systemctl --user daemon-reload
  start_attempted=1
  systemctl --user start nanoctl.service
else
  start_attempted=1
  start_launchd
  launchctl kickstart -k "$service_target"
fi
wait_for_service || fail "candidate service did not stay running"
if [ "$platform" = linux ] && ! path_exists "$staging/previous-service"; then
  enable_attempted=1
  systemctl --user enable nanoctl.service
fi
rollback=0

printf '\nnanoctl is installed and running.\n'
if [ -f "${config_path%/*}/labs.toml" ]; then
  "$binary_path" labs finish-update || printf 'Cannot reset Labs.\n' >&2
fi
printf 'Run `nanoctl update` at any time to update.\n'
case ":$PATH:" in
  *":$install_dir:"*) ;;
  *)
    case "${SHELL:-}" in
      */zsh) shell_profile="$HOME/.zshrc" ;;
      */bash) shell_profile="$HOME/.bashrc" ;;
      *) shell_profile="" ;;
    esac
    if [ -n "$shell_profile" ]; then
      # shellcheck disable=SC2016 # Keep HOME and PATH literal for the user's future shell.
      path_line='export PATH="$HOME/.local/bin:$PATH"'
      if ! grep -F "$path_line" "$shell_profile" >/dev/null 2>&1; then
        {
          printf '\n# nanoctl\n'
          printf '%s\n' "$path_line"
        } >>"$shell_profile"
      fi
      printf 'Added nanoctl to PATH for new terminals (%s).\n' "$shell_profile"
    else
      printf 'Add %s to PATH to run nanoctl directly.\n' "$install_dir"
    fi
    ;;
esac
if [ "$platform" = macos ]; then
  printf 'macOS may ask you to allow Screen Recording and Accessibility for nanoctl.\n'
  [ -z "$app" ] || printf 'Open nanoctl from %s to use it.\n' "$app_root"
fi

if [ -f "$config_path" ]; then
  legacy_device_id="$(awk -F '["\047]' '/^[[:space:]]*device_id[[:space:]]*=/ {print $2; exit}' "$config_path" 2>/dev/null || true)"
  if [ -n "$legacy_device_id" ]; then
    if [ "$platform" = macos ]; then
      security delete-generic-password -s dev.nanoctl.agent -a "$legacy_device_id" >/dev/null 2>&1 || true
    elif command -v keyctl >/dev/null 2>&1; then
      for ring in @s @u "$(keyctl get_persistent "$(id -u)" 2>/dev/null || true)"; do
        [ -n "$ring" ] || continue
        key="$(keyctl search "$ring" user "keyring-rs:$legacy_device_id@dev.nanoctl.agent" 2>/dev/null || true)"
        [ -z "$key" ] || keyctl invalidate "$key" >/dev/null 2>&1 || true
      done
    fi
  fi
  # Run this after the credential cleanup, which needs the old device_id.
  "$binary_path" config --clean || printf 'Old settings were not removed.\n' >&2
fi
tailscale_cli="$(command -v tailscale || true)"
if [ -z "$tailscale_cli" ] && [ -x /Applications/Tailscale.app/Contents/MacOS/Tailscale ]; then
  tailscale_cli=/Applications/Tailscale.app/Contents/MacOS/Tailscale
fi
if [ -z "$tailscale_cli" ] || ! "$tailscale_cli" status --json 2>/dev/null |
  grep -Eq '"BackendState"[[:space:]]*:[[:space:]]*"Running"'; then
  printf '%s\n' 'Warning: install/start Tailscale and sign in: https://tailscale.com/download' >&2
fi
if url_output="$("$binary_path" url --wait)"; then
  printf '%s\n%s\n' 'Open on a device connected to Tailscale:' "$url_output"
else
  printf '%s\n' 'URL unavailable yet; retry nanoctl url --wait after Tailscale is running.' >&2
fi
