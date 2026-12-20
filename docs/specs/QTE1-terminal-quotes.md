# QTE1 · Add terminal output to chat

Status: todo. Reference behavior and pinned sources are in [Quoting selections](../reference/selection-quotes.md#built-in-terminal).

## User outcome

Select output in a thread's built-in terminal and choose **Add to chat** from the selection
menu. A removable chip such as **Build lines 12–14** appears at the remembered composer
caret. Inspect the captured excerpt from the draft and the sent message. The provider
receives the captured lines when the message is sent. This works for embedded and remote
terminal sessions.

## Implementation

- Extend the existing terminal selection API to return text and source rows together.
  Derive one-based rows using T3's buffer convention. Check scrollback and soft wrapping
  against T3 before choosing the mapping. Preserve existing Copy behavior.
- Enable the action for a nonempty selection with a writable thread composer. On activation,
  revalidate the thread, terminal and selected text, and capture current rows. Handle a
  pending question as T3 does. Store an immutable excerpt in the thread draft and insert a
  chip at the remembered caret, preserving surrounding text. Removing the chip drops its
  draft record.
- Use T3's existing message contract. Store a `t3-context://v1/terminal/<id>` reference and
  matching v1 terminal record in `context.records`. Use the reference study and upstream
  fixtures for normalization, scoped IDs, limits and provider formatting. Preserve the
  text and record together across send failure, queue edits and sent-message projections.
  Use the existing draft lifecycle, including any persistence it already provides.
- On Kiln servers, project referenced records when building provider input, including turn
  start, queued start and steering. Keep message text and context in their original wire
  form for clients. Follow upstream handling for missing, repeated and invalid records,
  literal links inside code, and escaped excerpt content. Keep the provider projection
  reusable for QTE2 and QTE4.

## Acceptance and test seams

- Terminal tests cover scrollback, wrap and selection movement with a menu open.
- Composer checks cover caret insertion, removal, context-only send, thread switching,
  pending questions, send failure and queued edits. Sent chips show the captured excerpt
  after the buffer changes or closes.
- A wire fixture checks dispatch, persisted messages and provider text for start and
  steer. Verify both directions with an isolated T3 environment, including a Kiln client
  sending to T3 and a T3 client sending to Kiln.
- Verify pointer and keyboard activation and the accessible name and Click action in an
  isolated Kiln instance using headless `agent-desktop` on macOS. Check the resulting draft.
