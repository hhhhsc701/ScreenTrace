#!/bin/bash
set -euo pipefail

[[ $3 == / ]] || exit 0
console_uid=$(/usr/bin/stat -f %u /dev/console)
(( console_uid > 0 )) || exit 0
restart_file=/private/var/run/io.screentrace.desktop-install

case ${0##*/} in
    preinstall)
        /bin/rm -f "$restart_file"
        helper_dir=$(/usr/bin/mktemp -d /private/tmp/screentrace-install.XXXXXXXX)
        trap '/bin/rm -f "$helper_dir/stop-app"; /bin/rmdir "$helper_dir"' EXIT
        /bin/chmod 755 "$helper_dir"
        /usr/bin/install -m 755 "$(/usr/bin/dirname "$0")/stop-app" "$helper_dir/stop-app"
        stopped=$(/bin/launchctl asuser "$console_uid" /usr/bin/sudo -n -H -u "#$console_uid" \
            "$helper_dir/stop-app")
        if [[ $stopped == stopped ]]; then
            umask 077
            printf '%s\n' "$console_uid" > "$restart_file"
        fi
        ;;
    postinstall)
        [[ -f $restart_file ]] || exit 0
        read -r previous_uid < "$restart_file"
        /bin/rm -f "$restart_file"
        [[ $previous_uid == "$console_uid" ]] || exit 0
        if ! /bin/launchctl asuser "$console_uid" /usr/bin/sudo -n -H -u "#$console_uid" \
            /usr/bin/open -g -a /Applications/ScreenTrace.app; then
            printf '%s\n' 'ScreenTrace was installed. Open it from Applications.' >&2
        fi
        ;;
esac
