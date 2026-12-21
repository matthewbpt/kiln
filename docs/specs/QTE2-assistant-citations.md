# QTE2 · Cite selected assistant text

Status: todo. Depends on [QTE1](QTE1-terminal-quotes.md) for composer insertion and the provider projection entry point.
See [T3's assistant selection behavior](../reference/selection-quotes.md#assistant-output).

## User outcome

Select text within an assistant response and activate **Cite** near the selection. The
composer inserts a quote chip at the remembered caret and offers an optional comment about
the excerpt. A sent chip opens the saved quote and can take the user to the original
response. The excerpt remains available when the source has changed or is unavailable.

## Implementation

- Use Kiln's selectable assistant Markdown. Capture rendered text and a range scoped to
  one stable assistant message. Give the selection action an accessible name and keyboard
  access. Preserve the selection through activation and support Escape dismissal.
- Encode the citation using T3's v1 `t3-citation://` Markdown marker. Follow the upstream
  codec and fixtures for environment, thread and message identity, normalized UTF-16
  offsets, prefix and suffix, 8,000 UTF-16 code-unit selection limit and optional comment.
  Keep the quote and comment bound when the user edits or removes the chip.
- Resolve the source through existing thread/history navigation. Load older history when
  needed. Use T3's matching rules to recover the range on changed text and show the saved
  excerpt when the range is missing or ambiguous.
- Expand captured quotes for providers through the shared projection entry point on both
  start and steer. Match T3's numbered markers and escaped `<assistant_citations>` payload,
  including its distinction between quoted text and user-authored comments.

## Acceptance and test seams

- Selection checks cover rendered Markdown, Unicode offsets, single-response boundaries,
  empty and oversized selections, and a response that redraws during selection.
- Draft and sent-message checks cover insertion at the caret, editing a comment,
  removal, navigation into older history, and a missing or ambiguous source range.
- Verify provider expansion with upstream fixtures for repeat references, punctuation and
  escaping. Round-trip a citation between Kiln and an isolated T3 environment, including
  a message carrying both a citation and terminal context.
- Verify keyboard and pointer activation, the accessible name and Click action for Cite
  and chip controls, and the resulting draft or navigation on isolated macOS Kiln.
