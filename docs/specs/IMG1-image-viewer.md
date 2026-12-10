# IMG1: View attached images in the conversation

Status: ready for an agent. Crate: `kiln-app` (no server or protocol change).
Background: `docs/reference/attachments.md`.

## Problem Statement

I attach images (mostly screenshots) to messages, and in the conversation I can only see them as
small square thumbnails, cropped to fill the square. I can't read the text in them or check which
part of the screen I sent. Clicking one does nothing.

What Kiln has today:

- Sent images **do** render as thumbnails: 128 px squares, cropped. Files render as name and size
  chips.
- The desktop app already has the full image bytes behind each thumbnail. A message sent from this
  computer keeps the bytes it uploaded. Any other message's images are fetched once, through
  `assets.createUrl` and then a `GET` of the signed asset URL.
- While loading, a thumbnail is a "Loading…" placeholder. On failure it says "Could not load" and
  is never tried again for the rest of the session.
- Kiln's server already serves attachment assets as T3 does, and the client already talks to real
  T3 servers this way.

What is missing: any click or keyboard action on a thumbnail, an enlarged view, moving between a
message's images, a way to retry a failed load, and accessible names on thumbnails. Image zoom was
explicitly deferred when attachments were built (F1).

## Solution

Clicking an image in a sent message opens it large, over the whole window, on a dark backdrop. It is
shown uncropped, scaled down to fit and never scaled up, with its file name underneath. When the
message has several images, I can step through them with on-screen arrows or the left and right
arrow keys, and see which one I'm on ("shot.png (2/3)"). Escape, the close button, or a click on the
backdrop returns me to the conversation, where I was.

This follows T3 Code's expanded image preview, without its zoom, drawing and media actions.

## User Stories

1. As a user, I want to click an image I sent, so that I can see it large enough to read.
2. As a user, I want the whole image shown with its own proportions, so that nothing the thumbnail cropped is hidden.
3. As a user, I want a small image shown at its own size, not stretched, so that it stays sharp.
4. As a user, I want a large image scaled to fit the window, so that I see all of it without scrolling.
5. As a user, I want the image to refit when I resize the window, so that it is never cut off.
6. As a user, I want the file name under the image, so that I know which attachment I'm looking at.
7. As a user with several images on a message, I want next and previous buttons, so that I can compare them without closing the viewer.
8. As a keyboard user, I want the left and right arrow keys to step through a message's images, so that I don't need the pointer.
9. As a user, I want stepping past the last image to return to the first (and the reverse), so that I can cycle freely.
10. As a user, I want to see my position ("2/3"), so that I know how many images there are.
11. As a user with one image, I want no arrows or counter, so that the view stays clean.
12. As a user, I want Escape to close the viewer, so that I can get back quickly.
13. As a user, I want a close button, so that I can leave with the pointer.
14. As a user, I want a click on the dark area around the image to close the viewer, and a click on the image itself not to, so that I don't close it by accident.
15. As a user, I want the conversation at the same scroll position after closing, so that I don't lose my place.
16. As a user who was typing, I want focus back in the composer with my draft intact after closing, so that I can carry on.
17. As a keyboard user, I want to move focus to a thumbnail and open it with Enter or Space, so that I can view images without a pointer.
18. As a screen-reader user, I want each thumbnail announced as a button named for its image, so that I know what activating it does.
19. As a screen-reader user, I want the viewer's close, previous, next and retry controls named and actionable, so that I can use all of it.
20. As a user, I want the pointer to show that a thumbnail is clickable, so that I discover the feature.
21. As a user, I want nothing behind the viewer to scroll or react while it is open, so that I don't change things by accident.
22. As a user, I want up and down arrows not to switch threads while the viewer is open, so that the viewer doesn't vanish or change under me.
23. As a user, I want to view an image immediately after sending it, before the server has echoed the message, so that I can check what I just sent.
24. As a user, I want the viewer to stay open on the same image when the server's copy replaces my just-sent message, so that it doesn't flicker or close.
25. As a user, I want images sent from another client (such as the T3 mobile app) to open the same way, so that it doesn't matter where I sent them from.
26. As a user of a remote environment, I want its images to open like local ones, so that remote threads are not second class.
27. As a user connected to a real T3 server, I want its images to open too, so that Kiln works as its client.
28. As a user, I want an image that is still arriving to show "Loading…" in the viewer and appear when ready, so that I know to wait.
29. As a user, I want a failed image to say it could not be loaded and why, so that I understand what happened.
30. As a user, I want a Retry button on a failed image, so that I can recover after a dropped connection without restarting Kiln.
31. As a user, I want a successful retry to fix the thumbnail too, so that the conversation is consistent.
32. As a user, I want to step past a loading or failed image to the others, so that one bad image doesn't block the rest.
33. As a user, I want an image whose bytes can't be decoded to say so instead of showing a blank screen, so that I'm not left guessing.
34. As a user, I want an animated GIF to animate in the viewer, so that I see what I sent.
35. As a user, I want the viewer to close when I move to another thread (for example from a notification), so that it never shows one thread's image over another.
36. As a user, I want the viewer to close if its message goes away (I rewind the thread), so that it doesn't show something that no longer exists.
37. As a user, I want images on messages another agent sent into my thread to open too, so that every attached image behaves alike.
38. As a Linux user, I want the same behaviour with Linux's window frame, so that the close button is reachable and not under the window controls.

## Implementation Decisions

**Scope of what opens**

- Every attachment of type `image` on a user message in the transcript, whoever sent it. File chips
  and unknown attachment types are unchanged (SVG is sent as a file, so it stays a chip).
- The set you step through is the images of **that one message**, in message order, as in T3. Loading
  and failed images are part of the set, so the counter never changes. (T3 leaves out images it has
  no URL for, and its thumbnails for those can't be clicked.)

**State (the app model)**

- The model owns which image is open: thread, message, and the position among that message's images.
  Position, not attachment id: a just-sent attachment has a local id that the server's copy replaces.
- The model's interface is small: open (message, position), step (forward or back, wrapping), retry,
  close, and one read that gives what to draw: name, position, count, and one of loading, ready
  (bytes and MIME type) or failed (reason). The read is derived from the current transcript, so a
  replaced or removed message needs no extra bookkeeping.
- The viewer closes when the selected thread changes, when its message leaves the transcript, and
  when another full-window dialog or the command palette opens.
- Retry applies only to a failed image: mark it loading again and issue the same attachment load as
  the first time. The thumbnail and the viewer share that one cache entry. No automatic retry.

**Bytes, wire and environments**

- No new RPC, route, server change or capability check, and no second fetch: the viewer draws the
  bytes the thumbnail uses (T3 likewise opens the preview on the thumbnail's URL).
- The existing fetch, unchanged, for local, remote and real T3 environments:
  1. RPC `assets.createUrl` (scope `orchestration:read`) with
     `{resource: {_tag: "attachment", attachmentId, disposition: "inline"}}`, giving
     `{relativeUrl, expiresAt, imageDimensions?}`.
  2. `GET <environment base URL><relativeUrl>`, that is `/api/assets/<signed token>/<file name>`,
     with no bearer token: the signed token is the credential.
- Signed URLs expire (about 50 minutes), which does not matter here: the app keeps bytes, not URLs,
  and a retry asks for a new URL. Errors keep T3's words (`AssetAttachmentNotFoundError` reads
  "Attachment was not found."). With the environment disconnected the load fails at once and Retry
  works after reconnecting.
- `imageDimensions` is not needed: the decoded image gives its own size.

**Layout**

- An overlay over the whole window, drawn by the workspace like other dialogs but with a darker
  backdrop. It occludes the app behind it.
- The image is contained and scaled down only, inside a margin that leaves room for the arrows,
  close button and caption. The close button sits at the top right, below the title strip, so it
  does not collide with Linux's window controls.
- Previous and next appear only when there are two or more images.
- Loading and failed states are a fixed-size card in the middle, with the image's name; failed adds
  the reason and Retry. A decode failure shows "This image can't be displayed" (no Retry).

**Keys and focus**

- The viewer has its own key context. Escape closes; Left and Right step; Up and Down are swallowed.
  These must win over the workspace's thread-navigation and Escape bindings and over the composer's
  text field.
- It counts as an open dialog for the rest of the app. A confirmation or rewind prompt above it
  still takes Escape first.
- Opening moves focus to the close button and Tab stays among the viewer's controls. Closing returns
  focus to what had it before.

**Thumbnails**

- Image thumbnails and their loading and failed placeholders become buttons: focusable, pointer
  cursor, hover and focus ring, element ids unique per message and position. Size and cropping do
  not change, so transcript row heights do not change.

**Accessible names**

| Control | Role | Name |
|---|---|---|
| Thumbnail or placeholder | Button | `Preview <file name>` (T3's) |
| Viewer | Dialog | `Expanded image preview` (T3's) |
| Close | Button | `Close image preview` (T3's) |
| Arrows | Button | `Previous image` / `Next image` |
| Retry | Button | `Retry loading image` |

Each button exposes Click, routed through the same behaviour as pointer and keyboard.

**A related fix**

- When the server's copy of a just-sent message replaces the local one, the app carries the local
  bytes across by matching name and size, taking the first match. Two attachments with the same name
  and size would both show the first one's picture, which the viewer makes obvious. Match by position
  as well (the server keeps the order).

**Docs**

- On landing, update `docs/reference/attachments.md` (the Kiln section, and "image zoom" under Not
  done) and record the ticket in `docs/DONE.md`.

## Testing Decisions

Good tests drive what a user does and check what they see and which commands leave the app. They do
not check how the viewer stores its state or how it is laid out inside.

- **Main seam: the headless UI tests** (the workspace with a recording backend, updates pushed in).
  Click a thumbnail and assert the viewer, its caption and controls; step with buttons and arrow
  keys, including wrap-around; close by Escape, button and backdrop; a click on the image does not
  close; up and down do not change the selected thread; a thread switch closes it. For a message with
  server ids: loading, then pushed success; pushed failure, then Retry issues exactly one new
  attachment load, and success updates viewer and thumbnail. Enter on a focused thumbnail opens it,
  and focus returns to the composer on close. Assert roles and labels of every control. Prior art:
  the `html_render` card test (pushed bytes, asserted bounds, click) and the sidebar row test (roles
  and labels).
- **Existing second seam: the app model tests**, only for cases awkward to reach through the UI: the
  server's copy replacing a just-sent message while the viewer is open, the message being removed,
  and the same-name-and-size fix. Prior art: the composer attachment tests there.
- No new tests for the fetch: it is unchanged and already covered, including against a real T3
  server (`real_t3`, ignored by default).
- **Accessibility check** (required by `CLAUDE.md`; the headless platform builds no AccessKit tree):
  on macOS, headless `agent-desktop` against an isolated instance (`KILN_HOME` in a temp dir, a port
  other than 3773). Confirm each name and Click action in the tree and the resulting state after
  invoking it. Verify keyboard focus there too if the headless tests can't.
- A screenshot of the open viewer for `docs/reference/img/`, from the screenshot example.

## Out of Scope

- Zoom and pan (T3: click or pinch up to 8x, drag, `+` `-` `0`).
- Copy, save, open externally, "Add to chat", drawing on images, SnapShot extracted text.
- Opening composer thumbnails, queued-message attachments, images in agent replies, `html_render`
  cards, and images in the file viewer.
- Video, audio and PDF previews; HEIC conversion.
- T3's collage layout and larger single-image thumbnail.
- Evicting the decoded image cache; timeouts or progress for a stalled fetch (Close always works).

## Further Notes

IMG1 is not yet a row in `docs/PLAN.md`.

### Open questions

The spec assumes the recommended answer to each.

1. **Is fit-to-window enough, or do you need zoom?** Recommended: ship without zoom. A full-screen
   screenshot in a small window may still be hard to read; if so, zoom and pan is the next ticket.
2. **Should the arrows move across the whole thread's images?** Recommended: no, one message only,
   as T3 does.
3. **Should images not yet sent (in the composer) open too?** Recommended: not in this ticket; you
   asked about images in the conversation. It would be a small follow-up.
4. **Should images in agent replies open too?** Recommended: not in this ticket, for the same
   reason. T3 does open them, so it is a natural follow-up.
5. **Do you want copy or save from the viewer?** Recommended: not now.
