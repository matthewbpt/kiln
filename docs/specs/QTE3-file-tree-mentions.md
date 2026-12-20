# QTE3 · Add a file or folder to chat

Status: todo. This ticket can land independently. See the [T3 file tree action](../reference/selection-quotes.md#related-surfaces).

## User outcome

Open a file or folder's context menu in the Files panel and choose **Add to chat**.
The composer appends an inline path mention using the same display and send behavior as a
mention picked with `@`.

## Implementation

- Reuse the Files tree menu, the current chat target, and the composer mention serializer.
  Insert the workspace-relative path with appropriate spacing at the end of the draft.
  Retain the current draft text and handle an unavailable composer through the UI.
- Resolve the path in the active thread's checkout or worktree. Preserve existing mention
  escaping and path semantics for remote workspaces. Send through the existing mention
  format described in the [composer reference](../reference/composer.md#2--file-mentions).

## Acceptance and test seams

- Cover file and directory entries, paths containing spaces or punctuation, an existing
  draft, and a thread in a worktree or remote environment. The resulting mention is
  removable and the composer sends its correctly serialized path.
- Verify pointer and keyboard menu activation and the item's accessible name and Click
  action on isolated macOS Kiln. Confirm that the intended draft receives the mention.
