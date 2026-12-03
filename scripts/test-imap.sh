#!/bin/sh
# End-to-end sync test against a throwaway local Dovecot. Fresh, empty mailboxes on every run.
# Needs: brew install dovecot. Plain TCP on localhost: rootless Dovecot on macOS drops TLS sessions after login,
# so test builds of the app skip TLS (see connect() in sync.rs). Release builds always use verified TLS.
set -eu
cd "$(dirname "$0")/.."
D=$(mktemp -d); U=$(id -un); G=$(id -gn)
trap 'kill "$PID" 2>/dev/null || true; rm -rf "$D"' EXIT
cat > "$D/dovecot.conf" <<CONF
dovecot_config_version = 2.4.0
dovecot_storage_version = 2.4.0
base_dir = $D/run
state_dir = $D/state
log_path = $D/log
protocols = imap
listen = 127.0.0.1
default_internal_user = $U
default_login_user = $U
default_internal_group = $G
first_valid_uid = 1
mail_max_userip_connections = 0
default_vsz_limit = 9223372036854775807
mail_driver = maildir
mail_path = $D/mail/%{user}
mail_uid = $U
mail_gid = $G
ssl = no
auth_allow_cleartext = yes
passdb static {
  password = test
}
userdb static {
  fields {
    home = $D/home/%{user}
  }
}
service imap-login {
  chroot =
  inet_listener imap {
    port = 31143
  }
  inet_listener imaps {
    port = 0
  }
}
service anvil {
  chroot =
}
namespace inbox {
  inbox = yes
  separator = /
  mailbox Archive {
    auto = create
    special_use = \Archive
  }
  mailbox Trash {
    auto = create
    special_use = \Trash
  }
  mailbox Junk {
    auto = create
    special_use = \Junk
  }
}
CONF
"$(brew --prefix dovecot)/sbin/dovecot" -F -c "$D/dovecot.conf" & PID=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do nc -z 127.0.0.1 31143 2>/dev/null && break; sleep 0.5; done
(cd src-tauri && cargo test --lib -- --include-ignored "$@") || { echo "--- dovecot log"; cat "$D/log" 2>/dev/null; exit 1; }
