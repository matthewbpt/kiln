# Full-text thread search (F9)

How T3 Code searches thread messages, what we copied, and where we differ. Sources (read-only clone at
`~/projects/reference/t3code`): `packages/contracts/src/threadSearch.ts`, `OrchestrationV2SearchThreads*` in
`orchestrationV2.ts`, `packages/shared/src/paletteSearch.ts`, `apps/server/src/orchestration-v2/ThreadSearch.ts`,
`messageSearchIndex.ts`, `apps/web/src/components/CommandPaletteThreadItems.tsx`, `chat/threadFindStore.ts`,
`packages/client-runtime/src/state/threadSearch.ts`.

## 1. The wire

`orchestration.searchThreads` (unary, `orchestration:read`):

- Input: `{query, limit?, projectIds?, olderSettledBefore?, environmentLabel?, titlesOnly?}`. `query` is trimmed, 2–200
  chars; `limit` 1–50 (default 50). A bad input is a **defect** carrying the schema message, e.g.
  `"Expected a value with a length of at least 2\n  at [\"query\"]"` (captured from a real server).
- Result: `{matches: [{threadId, projectId, source: "user"|"assistant", snippet (≤240 UTF-16 units),
  messageCreatedAt|null, quality?, hits?, messageId?}]}`. Whole numbers are written as integers (`1`, not `1.0`).
  `snapshotSequence`/`threads` appear only with `olderSettledBefore`, which clients send only to servers advertising
  `shellOlderSettled`; we do not, and ignore those keys. `titlesOnly: true` answers `{matches: []}`.
- One match per thread: its best message. `quality`: 1 whole word, 0.8 a word start, 0.3 inside a word, +0.25 when the
  words are written together, else +0.1 when near. `hits`: how many of the thread's newest messages match at that
  quality. Failure: `OrchestrationSearchThreadsError {message: "Failed to search threads"}`.
- `thread.visit` carries `searchQuery` (≤200); with `opened: true` the server runs `recordThreadOpen`: the query, folded
  and cut to 32 units, becomes a *pick* (newest first, at most 3, dropped after 21 days); opens within 10 minutes of the
  last count once; the count decays by half every 14 days. Stored as `thread.opens = {openedAt, score, picks: [{query, at}]}`
  (epoch ms) and sent in the shell. Picks and use lift a thread when the same query is typed again.
- Not implemented: `orchestration.searchThread` / `searchThreadStream` (T3's server-side in-thread find over rendered
  markdown). Our server does not advertise `threadFind`, so clients do not call them; our own client finds locally.

Oracle: `crates/kiln-client/tests/real_t3.rs::thread_search_answers_as_a_real_t3_server_does` (ignored; seeds three threads
and asks a dozen queries). Its answers are the fixture `fixtures/ws/search-threads-real-t3.json`; 
`tests/thread_search.rs` runs the same scenario on our server and requires the same answers (modulo ids and times).
Differences seen: the installed `t3` 0.1.13 ignores `projectIds` (the source and we filter by them); our provider's failed
run leaves an assistant message naming the model, which the comparison drops.

## 2. Index and query (server)

T3 keeps a contentless FTS5 table, `tokenize = 'trigram remove_diacritics 1'`, fed by triggers on the messages table:
finished (`streaming = 0`) user messages written by the user (not agent notices) and assistant messages, outside subagent
threads, not the attachment-only placeholder; apostrophes folded straight. We do the same in `kiln-store` (`search.rs`,
migration 2: table, triggers, backfill). Search reads the newest 2000 hits (10 000 candidates are passed over to fill that;
an exact multi-word query reads every candidate) and only reaches live, unarchived threads of live projects that are neither
subagents nor side chats, excluding `async-answer:` messages and messages of rolled-back runs (or cancelled runs no shown
item carries). Query words of ≥3 chars (or 2 CJK) go to the index as quoted phrases (`NEAR(…, n)` for an exact query);
other words only narrow, via the grader. Without the index (2-char CJK) the newest 20 000 messages are scanned.

Ranking (`kiln-search`, a port of `paletteSearch.ts`): per message `MessageMatcher` grades quality and the snippet offset; per
thread the best (quality, then user over agent, then newest); then `rank_message_matches`: word matches first, then a pick
for the query, then quality, then `1+log2(1+hits)` × use boost (recency of the user's last message and open count, capped
2.5), then newest. Snippets (`build_search_snippet`): ~24 chars of lead, whitespace collapsed, `**` and backticks dropped,
links shown as their text, `…` where cut.

## 3. Highlights and opening a hit

Highlight offsets are **not** on the wire: the client finds them again in the snippet (`find_search_token_ranges`: long
tokens only, short tokens at word starts, exact queries only where the words sit together). Opening a hit sends
`thread.visit {opened: true, searchQuery}` and opens the thread's find on the message: `findForMessageMatch` picks the text
(the words together, else the longest word, whole where it can be) and `start = {entryId: messageId}`. T3 web then uses
`searchThread` to scroll and light up the occurrence.

## 4. Our app

- Palette: typing a query asks **every connected environment** (`orchestration.searchThreads`, answers merged as they
  arrive); an **In messages** section follows the title matches, at most 10 rows (`PALETTE_MESSAGE_LIMIT`), threads whose
  title already matches left out; each row is `Thread title  You:/Agent: …snippet…` with the match in bold.
- Opening a row selects the thread, sends the visit with the query (the pick), scrolls the transcript to the message, tints
  it and lights up the words in user messages; a pill `Found “…” ✕` clears it. Assistant messages are rendered markdown,
  which the gpui text view cannot partially highlight, so they get the tint only.
- Desktop find (⌘F / Ctrl+F) searches the active tab. In a thread it searches its loaded messages
  and proposed plans, shows a match count, and scrolls to the selected result. Earlier messages
  become searchable as they are loaded. It reports one result per matching message or plan and
  searches the Markdown source, so phrases split by inline formatting may not match. In a text
  file it opens the editor’s find bar. From a
  Markdown preview it switches to Source to search the file.
- Open File by Name (⌘P / Ctrl+P) searches the current thread’s checkout on its own environment
  via `projects.searchEntries` with `kind: "file"`. Selecting a result opens it in a file tab.
- Code: `kiln-search` (pure port), `kiln-protocol::orchestration::search`, `kiln-store::search`,
  `kiln-server::thread_search`, `kiln-domain` `thread.visit`, `kiln-app::model::search` (state, ranking, find target),
  `ui/palette.rs`, `ui/thread_view.rs`, `ui/mod.rs::jump_to_find_target`. Screenshots: `img/search-palette.png`,
  `img/search-jump.png` (`cargo run -p kiln-app --example screenshot -- out.png --demo --select "Fix flaky" --search-open "view-model"`).

## 5. Deferred

Server-side in-thread find via `searchThread(Stream)`; title ranking in the palette still uses our own fuzzy matcher (the T3
title scorer is ported in `kiln-search::rank_threads`, with typos, picks and PR/branch/project fields, but not wired into
the palette's thread rows, and without its "why it matched" hints); `projectIds` scope and `shellOlderSettled` older-settled
rows; assistant citation text (`search_text`); webhook-token redaction in snippets; a shown-order latch so late answers
do not reorder rows; archived-thread search.
