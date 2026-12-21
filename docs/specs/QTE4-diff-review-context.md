# QTE4 · Add a diff excerpt and comment to chat

Status: todo. Depends on [QTE1](QTE1-terminal-quotes.md) for structured context chips and provider projection.
See the [T3 diff and review-comment sources](../reference/selection-quotes.md#related-surfaces).

## User outcome

Choose a line or line range in Kiln's diff panel, leave a comment about it, and add it to
the current chat. The draft chip identifies the file and range. The sent message retains the
excerpt and comment even when the working tree or displayed diff changes.

## Implementation

- Use the existing diff panel and selection or gutter behavior. Capture the precise diff
  side, path, source lines and excerpt at action time. Offer the comment action with
  descriptive accessible controls and bind it to the originating thread.
- Build the v1 T3 `review-comment` reference and matching structured record. Use upstream
  contract and projection fixtures for the supported fields, bounds and escaping. Route it
  through QTE1's draft, send and provider projection paths, including queued edits.
- Render a readable file/range chip and allow inspection of the saved excerpt and comment
  in the draft and sent message. This ticket targets the existing diff panel. PR
  conversation import and publishing review comments to a forge are separate features.

## Acceptance and test seams

- Verify added and deleted lines, a multi-line selection, and a changed diff after capture.
  Check which range lands in the draft, removal, and the saved excerpt after send.
- Check command, projection and provider output against upstream review-comment fixtures.
  Verify an isolated T3 round trip and Kiln provider input for queued start and steer.
- Verify pointer and keyboard activation and the accessible names and Click actions for
  the new controls on isolated macOS Kiln, then confirm the excerpt and comment in chat.
