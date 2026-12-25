# Installed by `oxipar finder install`. Hands the selection to the PAR2 app.
app="$HOME/Library/Application Support/oxipar/PAR2.app"
if [ ! -d "$app" ]; then
    osascript -e 'display alert "The PAR2 actions are damaged" message "Run in Terminal: oxipar finder install"'
    exit 0
fi
job=$(mktemp -d "${TMPDIR:-/tmp}/oxipar-job.XXXXXX") || exit 1
printf '%s\0' "$@" >"$job/items"
echo @MODE@ >"$job/mode"
exec open -n --env "OXIPAR_JOB=$job" "$app"
