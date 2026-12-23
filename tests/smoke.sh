#!/bin/sh
# Drives the real binary in tmux against the mock agent. The clipboard is a stand-in.
set -eu
cd "$(dirname "$0")/.."
cargo build --quiet --example mock_agent --bin booth
root=$PWD
dir=$(mktemp -d "${TMPDIR:-/tmp}/booth.XXXXXX")
S="tmux -S $dir/sock"
trap '$S kill-server 2>/dev/null || true; rm -rf "$dir"' EXIT
mkdir -p "$dir/bin" "$dir/home/.config/booth"
printf '#!/bin/sh\ncat > "%s/clip"\n' "$dir" > "$dir/bin/pbcopy"
printf '#!/bin/sh\necho "2. added in the editor" >> "$1"\n' > "$dir/bin/editor"
printf '#!/bin/sh\necho "«data PNGf89504E470D0A1A0A00»"\n' > "$dir/bin/osascript"
chmod +x "$dir/bin/pbcopy" "$dir/bin/editor" "$dir/bin/osascript"
printf '[agents.mock]\ncommand = ["%s/target/debug/examples/mock_agent"]\nmode = "auto"\n' "$root" > "$dir/home/.config/booth/config.toml"

start() {
    $S kill-server 2>/dev/null || true
    # The new tmux server passes this environment on, so PATH needs no quoting.
    T=main
    HOME="$dir/home" PATH="$dir/bin:$PATH" VISUAL="$dir/bin/editor" $S -f /dev/null new-session -d -s main -x 44 -y 30 \
        "'$root/target/debug/booth' mock $*; sleep 30"
}
see() {
    for _ in $(seq 50); do
        # -J joins what the terminal wrapped, such as the command printed on quitting.
        $S capture-pane -t $T -p -J | grep -qF -- "$1" && return 0
        sleep 0.1
    done
    echo "FAILED: never saw \"$1\"" >&2
    $S capture-pane -t $T -p >&2
    exit 1
}
type_in() { $S send-keys -t $T -l "$1"; $S send-keys -t $T Enter; }
click() {
    y=$($S capture-pane -t $T -p | grep -nF -- "$1" | tail -1 | cut -d: -f1)
    line=$($S capture-pane -t $T -p | sed -n "${y}p")
    x=$(($(printf %s "${line%%"$1"*}" | LC_ALL=en_US.UTF-8 wc -m) + 2))
    $S send-keys -t $T -l "$(printf '\033[<0;%d;%dM\033[<0;%d;%dm' "$x" "$y" "$x" "$y")"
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
$S send-keys -t $T 2
see '"optionId":"no"'

type_in plan
see "Review your plan"
sleep 0.6
$S send-keys -t $T e
see "added in the editor"
sleep 0.6
$S send-keys -t $T c
type_in "too short"
see "└ too short"
$S send-keys -t $T s
see "Please update the plan"

$S send-keys -t $T -l "blocks @Cargo.to"
see "@Cargo.toml"
$S send-keys -t $T Enter
$S send-keys -t $T C-v
see "[image 1]"
$S send-keys -t $T C-g
# The plan above also says "added in the editor", and a key pressed before the editor closes is lost.
see "[image 1]2. added"
$S send-keys -t $T Enter
see "got text resource_link image"

type_in hang
see "working on it"
$S send-keys -t $T Escape
see Stopped.

$S send-keys -t $T C-f
see ":find"
type_in zebra
see "No match for zebra"

type_in hostile
see "still here"
see "echo hidden"
[ "$($S display-message -t $T -p '#{pane_title}')" != OWNED ] || { echo "FAILED: title was changed" >&2; exit 1; }

type_in crash
see "To pick up again"
$S send-keys -t $T C-d
see "booth mock --resume mock-"

start --resume mock-1
see "old question"; see "old answer"; see ready
type_in ":search nothing like this"
see "Find a session"; see "No sessions found"
$S send-keys -t $T Escape
see "old answer"; see ready

type_in hello
see "[ Copy ]"
sleep 0.6
type_in ":reload"
# The mock replays only its old conversation, so the new reply goes once booth has started again.
for _ in $(seq 50); do
    $S capture-pane -t $T -p | grep -qF "[ Copy ]" || break
    sleep 0.1
done
see "old answer"; see ready
$S capture-pane -t $T -p | grep -qF "[ Copy ]" && { echo "FAILED: :reload did nothing" >&2; exit 1; }

# A second agent beside the first. Both come back after a reload, and each can be picked up again.
type_in ":new nobody"
see "No agent called"
type_in ":new mock"
see "mock-2"
# Enter does nothing just after another agent comes on screen.
sleep 0.6
type_in hello
see "[ Copy ]"; see ready
sleep 0.6
type_in ":reload"
see "old answer"; see "mock-2"; see ready
type_in ":close"
see "Closed mock-2. To pick up again"
sleep 0.6
type_in ":quit"
see "&& booth mock --resume mock-1"

start --resume
see "Find a session"; see "Type to search"

start
see ready
# The server already has the test environment, so a second window gets it too.
$S new-session -d -s other -x 60 -y 30 "'$root/target/debug/booth' mock --name helper; sleep 30"
T=other
see "helper  "; see ready
T=main
type_in "tell helper greetings-from-mock"
see "Sent #1"
T=other
see "message from mock"
see "greetings-from-mock"
type_in ask
see "rm -rf ./build"
T=main
# A long folder name pushes the end of this off the narrow window.
see "● helper"; see ") needs y"
echo "smoke test passed"
