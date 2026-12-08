# Part of print-choice.sh: runs in dbus-run-session on the Xvfb display. Usage: sh print-choice-inner.sh BIN TMPDIR
here=$(dirname "$0")
g=$1
t=$2
python3 -I "$here/fake.py" "$t/log" &
f=$!
sleep 1
failed=0
check() { # NAME EXPECTED ACTUAL
    if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: expected [$2], got [$3]"; failed=1; fi
}
setting() { # VALUE: the setting already_playing in the fake daemon
    gdbus call --session -d io.github.wireless_cable.Sjurygg -o /io/github/wireless_cable/Sjurygg \
        -m io.github.wireless_cable.Sjurygg.Daemon1.SetSetting already_playing "<'$1'>" > /dev/null
}
ask() { # NAME EXPECTED-STDOUT KEYS...: start the dialog, send the keys, compare stdout and the exit status (RC,
    # default 0). With DEBUG=1, G_MESSAGES_DEBUG=all is set.
    name=$1
    want=$2
    shift 2
    : > "$t/log"
    env ${DEBUG:+G_MESSAGES_DEBUG=all} "$g" --ask-queue --device cast:1 --print-choice > "$t/out" 2> "$t/stderr" &
    p=$!
    sleep 4
    python3 -I "$here/keys.py" "$@"
    sleep 1
    if kill -0 $p 2> /dev/null; then kill $p; fi
    wait $p && rc=0 || rc=$?
    check "$name: stdout" "$want" "$(cat "$t/out")"
    check "$name: exit status" "${RC:-0}" "$rc"
    check "$name: no cast" "" "$(grep '^cast' "$t/log" || true)"
}
# The setting "ask": the dialog shows. Escape closes it: cancel, and the setting does not change.
ask Escape cancel Escape
check "Escape: no setting" "" "$(grep '^set' "$t/log" || true)"
# Return sends the default choice "Add to the queue". "Remember my choice" is on: the setting changes.
ask Return append Return
check "Return: setting" "set already_playing 'append'" "$(grep '^set' "$t/log" || true)"
# The first focus is on Send. Two Tab stops and Space pick "Replace and play now". Tab goes to "Remember my
# choice", Space clears it.
setting ask
ask "Replace, no remember" replace Tab Tab space Tab space Return
check "Replace, no remember: no setting" "" "$(grep '^set' "$t/log" || true)"
# A stored choice gives its word at once, with no dialog.
for stored in replace append; do
    setting "$stored"
    start=$(date +%s)
    out=$("$g" --ask-queue --device cast:1 --print-choice) && rc=0 || rc=$?
    check "stored $stored: stdout" "$stored" "$out"
    check "stored $stored: exit status" 0 "$rc"
    check "stored $stored: no dialog" 1 "$(( $(date +%s) - start < 3 ))"
done
# With G_MESSAGES_DEBUG, the GLib debug messages go to stderr, and stdout holds only the word.
# The control: stderr has the debug messages, so GLib did write them.
setting ask
DEBUG=1 ask "debug, Escape" cancel Escape
check "debug: messages on stderr" 1 "$(grep -c -m 1 DEBUG "$t/stderr")"
setting append
out=$(G_MESSAGES_DEBUG=all "$g" --ask-queue --device cast:1 --print-choice 2> "$t/stderr") && rc=0 || rc=$?
check "debug, stored append: stdout" append "$out"
# Files with --print-choice: a usage error, exit status 2, nothing on stdout.
out=$("$g" --ask-queue --device cast:1 --print-choice /m/a.mkv 2> /dev/null) && rc=0 || rc=$?
check "files: exit status" 2 "$rc"
check "files: stdout" "" "$out"
# The daemon does not answer. A dialog shows the error; Escape closes it. Exit status 1, no word.
kill $f
wait $f 2> /dev/null
RC=1 ask "no daemon" "" Escape
exit $failed
