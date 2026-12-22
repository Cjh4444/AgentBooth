#!/bin/sh
# Drives the real binary in tmux against the mock agent. The clipboard is a stand-in.
set -eu
cd "$(dirname "$0")/.."
cargo build --quiet --example mock_agent --bin acpx
root=$PWD
dir=$(mktemp -d "${TMPDIR:-/tmp}/acpx.XXXXXX")
S="tmux -S $dir/sock"
trap '$S kill-server 2>/dev/null || true; rm -rf "$dir"' EXIT
mkdir -p "$dir/bin" "$dir/home/.config/acpx"
printf '#!/bin/sh\ncat > "%s/clip"\n' "$dir" > "$dir/bin/pbcopy"
printf '#!/bin/sh\necho "2. added in the editor" >> "$1"\n' > "$dir/bin/editor"
chmod +x "$dir/bin/pbcopy" "$dir/bin/editor"
printf '[agents.mock]\ncommand = ["%s/target/debug/examples/mock_agent"]\nmode = "auto"\n' "$root" > "$dir/home/.config/acpx/config.toml"

start() {
    $S kill-server 2>/dev/null || true
    # The new tmux server passes this environment on, so PATH needs no quoting.
    HOME="$dir/home" PATH="$dir/bin:$PATH" VISUAL="$dir/bin/editor" $S -f /dev/null new-session -d -x 44 -y 30 \
        "'$root/target/debug/acpx' mock $*; sleep 30"
}
see() {
    for _ in $(seq 50); do
        $S capture-pane -p | grep -qF -- "$1" && return 0
        sleep 0.1
    done
    echo "FAILED: never saw \"$1\"" >&2
    $S capture-pane -p >&2
    exit 1
}
type_in() { $S send-keys -l "$1"; $S send-keys Enter; }
click() {
    y=$($S capture-pane -p | grep -nF -- "$1" | tail -1 | cut -d: -f1)
    line=$($S capture-pane -p | sed -n "${y}p")
    x=$(($(printf %s "${line%%"$1"*}" | LC_ALL=en_US.UTF-8 wc -m) + 2))
    $S send-keys -l "$(printf '\033[<0;%d;%dM\033[<0;%d;%dm' "$x" "$y" "$x" "$y")"
}

start
see ready; see Auto
type_in hello
see "[ Copy ]"
click "[ Copy ]"
see Copied
[ "$(cat "$dir/clip")" = "echo $(printf 'x%.0s' $(seq 120)) done" ] || { echo "FAILED: wrong clipboard" >&2; exit 1; }

type_in ask
see "rm -rf ./build"
sleep 0.6
$S send-keys 2
see '"optionId":"no"'

type_in plan
see "Review your plan"
sleep 0.6
$S send-keys e
see "added in the editor"
$S send-keys c
type_in "too short"
see "└ too short"
$S send-keys s
see "Please update the plan"

type_in hang
see "working on it"
$S send-keys Escape
see Stopped.

type_in hostile
see "still here"
see "echo hidden"
[ "$($S display-message -p '#{pane_title}')" != OWNED ] || { echo "FAILED: title was changed" >&2; exit 1; }

type_in crash
see "To pick up again"
$S send-keys C-d
see "acpx mock --resume mock-1"

start --resume mock-1
see "old question"; see "old answer"; see ready
echo "smoke test passed"
