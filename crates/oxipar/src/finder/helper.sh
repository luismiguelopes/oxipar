#!/bin/sh
# The parts of the Finder actions that must work without oxipar: starting it, and
# removing the actions. Installed by `oxipar finder install`, removed by `remove`.
#
# A job is a directory with: mode (create, check or repair), items (the paths selected,
# each ended by a NUL), pid, progress and result (kind, heading, then the details).

services="$HOME/Library/Services"
support="$HOME/Library/Application Support/oxipar"
prefix=io.github.luismiguelopes.oxipar

# Prints the first oxipar that knows this version of the actions. Otherwise fails, and
# prints one that is too old, if there is one.
find_oxipar() {
    old=
    installed=$(cat "$support/oxipar-path" 2>/dev/null)
    for candidate in "$installed" /opt/homebrew/bin/oxipar /usr/local/bin/oxipar \
        "$HOME/.cargo/bin/oxipar"; do
        [ -n "$candidate" ] && [ -f "$candidate" ] && [ -x "$candidate" ] || continue
        if [ "$("$candidate" finder protocol 2>/dev/null)" = 1 ]; then
            printf '%s\n' "$candidate"
            return 0
        fi
        [ -n "$old" ] || old=$candidate
    done
    printf '%s\n' "$old"
    return 1
}

start() {
    job=$1
    rm -f "$job/result" "$job/progress" "$job/pid"
    if oxipar=$(find_oxipar); then
        "$oxipar" finder run "$job" </dev/null >/dev/null 2>"$job/errors" &
        echo $! >"$job/pid"
        echo started
    elif [ -n "$oxipar" ]; then
        version=$("$oxipar" --version 2>/dev/null)
        printf '%s\n' unavailable "oxipar is too old" \
            "Found: ${version:-unknown version}, in $oxipar" "" \
            "Update it in Terminal, with the command for the way it was installed:" \
            "brew upgrade oxipar" "cargo install oxipar" >"$job/result"
        echo unavailable
    else
        printf '%s\n' unavailable "oxipar was not found" \
            "How to install it: https://github.com/luismiguelopes/oxipar#installation" "" \
            "Or remove these actions from Finder." >"$job/result"
        echo unavailable
    fi
}

running() {
    pid=$(cat "$1/pid" 2>/dev/null) && [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null
}

# Creates the result when oxipar ended without one.
need_result() {
    [ -s "$1/result" ] || {
        printf '%s\n' error "oxipar stopped unexpectedly"
        tail -n 5 "$1/errors" 2>/dev/null
    } >"$1/result"
}

# Deletes a workflow only if it is ours.
remove_workflow() {
    id=$(plutil -extract CFBundleIdentifier raw -o - "$1/Contents/Info.plist" 2>/dev/null)
    case $id in
    "$prefix".*) rm -rf "$1" ;;
    esac
}

remove() {
    remove_workflow "$services/Create PAR2.workflow"
    remove_workflow "$services/Verify or Repair PAR2.workflow"
    rm -rf "$support/PAR2.app"
    rm -f "$support/oxipar-path" "$support/helper.sh"
    # Only if nothing else is in it.
    rmdir "$support" 2>/dev/null
    return 0
}

case $1 in
start) start "$2" ;;
progress) if running "$2"; then echo running && cat "$2/progress" 2>/dev/null; else echo ended; fi ;;
stop) running "$2" && kill -TERM "$pid" ;;
kind) need_result "$2" && sed -n 1p "$2/result" ;;
heading) sed -n 2p "$2/result" ;;
details) sed 1,2d "$2/result" ;;
repair) echo repair >"$2/mode" ;;
finish) case $2 in */oxipar-job.*) rm -rf "$2" ;; esac ;;
remove) remove ;;
esac
exit 0
