# `:find`: search the current conversation

Not built yet. Proposed by an agent in an acpx session and accepted by the user.

## Context
acpx draws its own full-window transcript, so iTerm's cmd+F can't reach anything scrolled off screen. In a long session the only way back to an earlier command or answer is the wheel or page up. `:find` jumps to it. This is separate from the resume and search milestone, which searches old sessions.

## Behaviour
- `:find some words` jumps to the newest matching line and highlights it. Case is ignored.
- **ctrl+f** starts a search: it puts `:find ` in the prompt, ready to type. An unsent draft is set aside and comes back after the search, or on esc or ctrl+c. While the search is open, esc and ctrl+c close it instead of stopping the agent. ctrl+f then enter repeats the last search.
- If an approval or question arrives while a search is open, the search closes and the draft comes back. Otherwise enter would send the `:find` text as the answer.
- ctrl+f does nothing while an approval, question or picker is open, or on the review screen.
- `:find` alone goes to the next older match, wrapping back to the newest.
- No match shows the toast "No match for …" and the view doesn't move. `:find` with no earlier search shows "Type :find and what to look for".
- Clicking `↓ newest` returns to the bottom, as now.
- It searches what is laid out, so collapsed thinking and tool output are not searched.

## Changes
1. **`src/transcript.rs`**: add `find(&self, words: &str, before: usize) -> Option<(usize, usize)>`.
   - Walk `rows()`, joining wrapped rows with `Row::join` and `Row::slice`, so a match split by wrapping is still found.
   - Return the first and last row of the last matching line that starts above `before`.
2. **`src/app.rs`**
   - Add a `find: String` field holding the last search.
   - Add `"find"` to `command()`, calling a new `find_command(value)`:
     - Call `transcript.layout()` first, because text streamed since the last draw has no rows yet.
     - New words search from the bottom. A bare `:find` searches above `selection.from`, or from the bottom if nothing is selected. If nothing is above, retry from the bottom.
     - On a hit, reuse `Selection` with `moved: true` for the highlight. Set `top` two rows above the match, then call `scroll(0)` to clamp it.
   - `App::draft` already sets a prompt aside while a question is open (`park_draft`). Close an open search there first, so the real draft is what gets parked.
   - Add a field for the draft a search sets aside, and a ctrl+f branch in `key()`, after the panel check and only when no panel is open. If no search is open, move the composer text into it and set `:find `.
   - Put that draft back at the end of `submit()`. Check it first in the esc branch and in `interrupt()`, before either one can stop the agent.
   - Add `:find` to `completions()` and one line covering it and ctrl+f to `HELP`.

## ctrl+f and cmd+F in iTerm
- **ctrl+f** normally reaches acpx, because iTerm's own find is cmd+F. Nothing in acpx uses ctrl+f today, so no override is needed.
- **cmd+F** is taken by iTerm before acpx sees it, so acpx can't override it. To use it anyway, add a key binding in the iTerm profile used for acpx: Settings > Profiles > Keys > Key Mappings, cmd+F, action "Send Hex Code", value `0x06`. That sends ctrl+f. Other windows using the same profile lose iTerm's find, so a separate acpx profile is best. This is an optional setting for the user to make; don't write code for it.

No new dependency or panel. Left out: regex, a match counter, and searching collapsed output.

## Tests (`src/app_tests.rs`, using `Rig`)
- An old match scrolled off screen comes into view, and bare `:find` moves to the older one, then wraps.
- In a 40-column window, a phrase split by wrapping is found.
- ctrl+f with a draft: the draft returns after enter, esc and ctrl+c, and closing the search while the agent works sends no `Cancel`.
- ctrl+f while an approval or question is open changes nothing.
- A question that arrives during a search closes it: enter doesn't answer with the `:find` text, and the draft comes back afterwards.
- No match leaves the scroll position alone and shows the toast.

## Verification
- `just check`, `just test`, `just clippy`, then `just smoke`.
- By hand: run a long session, scroll away, and try ctrl+f while the agent is still streaming. If the iTerm mapping is set up, check cmd+F too.

## Load and risk
- Load: about 6 windows, one conversation each. Each search is one pass over the laid-out rows, only on enter.
- Trust boundary: none crossed. The text was already sanitized, and nothing is sent or stored.
- Not checked: the iTerm mapping, and speed on a very large real transcript.
