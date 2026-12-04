# AGENTS.md

Orientation for AI agents (and humans) working on **prowl**. Keep this file up
to date in the same change whenever the architecture, modules, queries, data
model, or workflow change.

## What prowl is

A small terminal dashboard that watches a GitHub repo and re-renders on an
interval. It has two **views**, toggled with **Tab** (and chosen for one-shot
output with `--view`):

- **Mine** (default): **My open PRs → Merge Queue → My merged PRs → My
  Shipments** (headers accented green / peach / mauve / blue respectively).
- **Reviews**: **Reviews** (open PRs awaiting / under my review, each with a
  per-row review-state glyph) **→ Reviewed & merged** (merged PRs I reviewed).

The watch puts optional help above the active view. One-shot output puts help
below it. An optional search prompt and a
`^R refresh (every 5m) - tab switch view - enter open -
r/R read - y copy - / search - ? help` footer (which also shows the refresh
interval, and reads `^R refreshing` while a fetch is in flight; `^R` means
`Ctrl-R`). While watching, the very top shows a `my PRs / reviews` tab strip
with the active view accented. It rings the terminal bell when one of your PRs
merges or an open PR's status changes, and flags the changed rows until marked
read (the bell and change markers track the Mine view only). The watch fetches
the active view on every refresh and the inactive view on every second one;
`Ctrl-R` fetches both. When the shown view is older than the other, a dim
`updated 6m ago` line shows its age.
The interactive watch runs on the
[**uncurses**](https://github.com/aymanbagabas/uncurses) toolkit with an event
loop: it shows an *inline* `Loading...` frame, then enters the **alternate
screen** once the first fetch lands (or immediately when there's a
cache to paint), where that bottom block is **pinned** to the last rows and the
body scrolls to the selection. Interactive `--once` uses an *inline* surface instead:
a `Loading...` frame while the fetch runs (abortable with `q`), then the dashboard
is left in the terminal. Piped/non-TTY output is plain text printed straight to
stdout, so the dashboard stays pipe-friendly and URLs can be OSC-8 hyperlinks.

Watch mode supports mouse input. The wheel scrolls three lines without a
selection change. A left click selects a row, opens its exact hyperlink, or
switches tabs. `Ui::mouse_event` uses row positions from the body painters,
with the same viewport offset as the frame composer. It reads hyperlinks
directly from the displayed screen cells, even when width negotiation changes
the width policy before a repaint.
It honors search, queue deduplication, help, and the pinned bottom block.
`App::enter_alt` enables basic `MouseTracking`; `Program` restores it across
suspend/resume and disables it at teardown. Inline and one-shot output never
enable mouse input.
The dashboard still accepts input after the first fetch fails without cached data.

Watch mode reports OSC 7577 resume commands through `uncurses::Program` when
the terminal supplies a token. The report includes startup CLI arguments, the
resolved repo, active view, and startup working directory. Config and environment
reload on restart; transient UI state does not. View changes and Unix resume
update the report; explicit quit clears it, while signals and errors retain it.
Git and browser child processes do not inherit the OSC 7577 token. One-shot and
non-TTY output do not report resume commands.

## Golden rules

- **Transport is the native GitHub API over HTTP** (`ureq` + rustls), not the
  `gh` CLI. `github::Client` sends a Bearer token with a User-Agent +
  `X-GitHub-Api-Version`. GraphQL is a `POST /graphql` with `{query, variables}`;
  section fetches use `graphql_with_errors` to retain usable data and its
  GraphQL `errors`; `parse_graphql` is for data-only parsing. REST is `GET /<path>`.
- **Auth** lives in `auth.rs`: token resolution is `PROWL_TOKEN` → `GITHUB_TOKEN`
  → OS keyring / chmod-600 file → OAuth **device flow** (interactive). The OAuth
  App client id is public and embedded. `--login` forces the device flow. The
  device prompt is written to stderr, so its link is styled from stderr's own
  TTY/profile detection and stays plain when stderr is redirected.
- **The terminal toolkit is `uncurses`** (the author's own low-level library):
  its `style::Style` carries SGR and cells carry OSC-8 links, `Program` owns raw mode / the
  alternate screen / input / teardown while `Screen` is the renderer it draws
  through (`program.screen_mut()`), and `text` provides width math.
  Don't reach for a higher-level TUI framework (ratatui, etc.): the watch is a
  full-repaint dashboard, and one-shot output must degrade to plain piped text.
- **Styling:** built on `uncurses::style::Style` (SGR incl. 24-bit truecolor)
  and cell links. There is **one painter**: the dashboard is
  drawn straight onto an `uncurses` surface with `set_str`. Plain-vs-styled is
  not a code branch — the surface's color `Profile` downsamples at encode/render
  time, and `Profile::Disabled` (non-TTY/piped) drops SGR and hyperlinks, so
  piped output is plain automatically. Glyph-vs-letter and bar-vs-parens are the
  one content choice, driven by an `ascii` flag (`--ascii`, or a `Disabled`
  profile).
- **One status palette.** Colors and glyphs live only in `status.rs` (Catppuccin
  Mocha + Nerd Font), as `uncurses::color::Color` constants. Don't redefine them.

## Layout (lib + thin bin)

`src/main.rs` is a thin binary calling `prowl::run()`. `src/lib.rs` orchestrates
(painting the dashboard onto a surface, encoding the one-shot frame, and the
watch event loop); everything else is testable modules:

- `cli.rs` — clap derive CLI, `Section` enum, `View` (Mine/Reviews, `--view`,
  `.toggle()`), `ReviewScope` (Direct/All, `--review-scope`, `.qualifier()`),
  `OpenSort` (Updated/Created, `--sort-open`, newest first, My open PRs only),
  `--required` for required-only CI counts, `--link-format` for copied links
  (default `{url}`; supports `{title}` and `{url}`),
  `--bell=true/false` (default true, with `--no-bell` retained as an alias),
  duration parser (`s/m/h/d/w`), `--max-quota-usage` (0 disables, otherwise
  1–100 percent), and the `AFTER_HELP` block documenting config
  syntax and the interactive watch-mode keys. `Cli::load` parses CLI arguments
  first so help, version, and usage errors never read config, then applies saved
  defaults and parses again.
- `config.rs` — startup defaults from `$XDG_CONFIG_HOME/prowl/config`, then
  `$APPDATA/prowl/config`, then `~/.config/prowl/config` (empty environment
  variables are ignored). Each line is a long flag name without `--` plus its
  literal value; blank lines and full-line `#` comments are skipped. Values use
  clap's existing parsers and runtime defaults (`clap`'s `string` feature);
  CLI > file > built-ins, with the last repeated config entry winning.
  `no-bell` is normalized to the inverse `bell` value for compatibility.
  A missing file is ignored; other read errors and invalid settings are fatal,
  with invalid lines identified by path and line number. Read only at startup,
  not on refresh.
- `github.rs` — `Client` (HTTP `graphql()`/`get()`), `Repo`, `me()`,
  `default_branch()`, `detect_repo()` (parses the git `origin` remote),
  `parse_graphql()`. Client clones share rate-limit deadlines: primary REST
  core and GraphQL budgets stay separate, while secondary limits block both.
  A cooldown refusal is a typed `RateLimited` error (same message) that
  `me()` downcasts. `me()` uses REST `GET /user`; only when that is refused
  by a core cooldown or limit does it send one `viewer { login }` query through
  the normal GraphQL gate, so a core-exhausted start still renders GraphQL
  sections. A secondary limit, GraphQL limit, 401, or other 403 does not fall
  back, and nothing is retried, waited for, or persisted. `--login` shares it.
  REST sections (shipments, release annotations) stay unavailable until core
  resets.
  Clones also share a per-client, in-memory cache of up to 32 successful REST
  GET responses with ETags. The cache keeps only fields parsed by the caller,
  promotes reused entries ahead of older unused entries, and sends
  `If-None-Match` for matching GETs; a `304` reuses the cached body. It does not
  reduce HTTP request count, is isolated between clients/tokens, and does not
  apply to GraphQL.
  Clones also share session-only core and GraphQL quota observations from
  response headers, including error and 304 responses. Valid samples replace
  older ones and expire at reset; missing headers retain unexpired samples.
  No quota probes are sent. HTTP status, headers, and GraphQL errors identify
  limits; a successful last response with zero remaining quota still returns its
  data. The test-only
  `github::fake` supplies in-memory responses and a controlled clock through
  the same response/error/cooldown path, logging each dispatch past the gate
  (`METHOD /path?query`) and the `If-None-Match` value.
- `auth.rs` — device-flow login + token storage (keyring/file).
- `model.rs` — serde structs + `fetch_*` for the queries; query strings, built
  with `concat!` from shared selection macros (`repository_selection!`,
  `mine_search!`, `review_searches!`, and the `rev`/`merged` fragments). Covers
  the Mine query paths plus `REVIEWS_QUERY`, which combines capped `requested:`
  and `reviewed:` open-review searches (which do not overlap, and return
  `issueCount`) with the reviewed-and-merged search. The Mine merged search
  rides in
  the first Mine GraphQL request: the combined queue-and-Mine request, the
  queue request when My PRs are hidden, or Mine page 1 when the queue is hidden.
  `WATCH_MINE_REVIEWS_QUERY` combines Reviews searches with enabled Mine
  sections when both views are due and My PRs, Merge Queue, or My merged PRs is
  shown; it includes the Mine merged search once when enabled, and skips Mine-page and
  default-branch data when neither My PRs nor Merge Queue is shown.
  `REVIEWS_QUERY` never carries Mine merged; a standalone search is needed only
  when no Mine, queue, or two-view watch request can carry it. Alias errors stay
  scoped to their sections. My PRs and
  Merge Queue share a refresh-scoped cache of complete required rule contexts.
  GraphQL partial-data errors warn in each affected section, including a
  section that consumes warned shared rule data; the cache adds no requests.
  A Reviews node whose `reviews` field errors (`ReviewPrNode.reviews` is an
  `Option`) keeps its row and counts as having none of my reviews: `Awaiting`
  from `requested`, `Reviewed` from `reviewed`. A failed `requested`/`reviewed`
  alias or a null `commits` node still fails the section: both fields are
  non-null in the schema, so the null propagates and no row survives.
  Watch mode also keeps a session-only memo for required-context lookups,
  both in separate Mine fetches and when combined with Reviews.
  It skips commit-context POSTs only for matching PR, commit, base-ref,
  and rule identity (including active-rule integration IDs) when every expected
  context was reported, or, for an incomplete result, when the commit's
  sorted `checkRunCountsByState` / `statusContextCountsByState` from the
  current section response also match the lookup that stored it. A hit
  recomputes `missing` from the stored reported set. It is not used by one-shot output or `--required`;
  skipped or failed sections keep their entries, while successful sections
  discard entries for targets no longer shown. The memo is not persisted.
  It reads required context names from each distinct base ref's `refUpdateRule`
  and all pages of active `rules`, in groups of up to five refs per GraphQL
  request, once per distinct ref across the enabled sections. When both sections
  are enabled, the first Mine request also includes the merge queue and seeds
  the default ref's first page; otherwise the enabled section's first request
  seeds it. Remaining pages are fetched only if an enabled section uses that
  ref. Each ref advances its own rules cursor. Missing required
  contexts are added to `RUN` in both normal and required-only mode, after
  comparing them with the commit's paginated `isRequired` contexts (the
  speculative commit for queue entries, not the PR head). Entries without a
  speculative commit count all expected checks as missing but have no BUILD
  start.
- `status.rs` — **the** palette: `Approval` (RequiredApproved/Approved/Pending)
  with `approval_of` (`reviewDecision: APPROVED` means all required reviews are
  approved; otherwise any `latestOpinionatedReviews` approval means Approved),
  `approval_mark` (a `Mark`: glyph or ASCII letter, color style, and legend
  meaning) and `APPROVAL_ORDER`; the conflict marker — `conflicts_of` (true when `mergeable`
  or `mergeStateStatus` reports a conflict; every other reason a merge waits has
  its own column), `conflict_marker` and `CONFLICT_MEANING`; the check semaphore — `Lamp` (Fail/Running/Pass),
  `lamp_color`, `Checks` (fail/running/pass counts) and the state→lamp maps
  `check_run_lamp` / `status_context_lamp`; `Status` + `derive_status`, which is
  now only the bell's coarse change key (nothing renders it); and the
  Reviews-view `ReviewState` (Awaiting/ReReview/Updated/Reviewed) with
  `review_mark` and `REVIEW_ORDER`. Colors are `uncurses::color::Color` constants and `fg(Color)`
  builds the foreground `Style`.
- `render.rs` — the surface painters: `paint_table`/`paint_header`/`paint_dim`/
  `paint_footer`/`paint_tabs`/`paint_search_prompt`/`paint_help` write onto any
  `&mut impl TextSurface` using the surface's own `str_width` (no in-house width
  math) and `set_str` (column gaps are implicit — unpainted cells stay blank, so
  no padding is emitted). `Cell` (text and a `uncurses::text::Pen`: style plus optional OSC-8 link) /
  `Table`, `truncate` (uncurses' width-aware truncator), and the
  responsive table layout. Tables fill the live surface width; `TITLE` is the
  largest flexible column and optional `BRANCH` is second. As width falls,
  columns right of `TITLE` disappear from right to left, with `BRANCH` removed
  last; `FAIL`/`RUN`/`PASS` hide as one semantic group, never as partial lamps.
  `TableAlignment` shares the two-column gutter (marker, glyph) and PR widths
  across all
  tables in a view; when branches are shown it also shares TITLE width, so PR,
  TITLE, and BRANCH all start on the same columns. Mandatory columns clip when
  they cannot fit; the dashboard never rejects a terminal size. Piped output and screenshots use
  `OUTPUT_WIDTH` = 120 because they have no live screen dimensions. Headers (with an optional dim
  count badge and trailing note — the queue ETA), the `tabs` view-switcher strip,
  the leading-column `change_marker` and the selected-row highlight
  (`highlight_row` paints the selection background edge to edge across one
  screen row, once the body is painted — so it covers the
  hand-laid-out shipments section too, and the change marker stays visible
  underneath instead of being overwritten by a caret), the key-hint footer
  (carrying the refresh interval and the `enter open` / `/ search` hints, plus
  `+ resize for more` when width hides information), the search prompt
  line (the `/` query + match count; it paints no cursor and instead *returns*
  the caret cell, so the watch can park the terminal's real one there), and the
  help legend
  (`paint_help(view, …)` — movement and read/refresh key lines then, contextual: the
  approval glyphs and the conflict marker for Mine, review glyphs for Reviews; the column headers
  speak for themselves and are not repeated; first in the scrolling watch body,
  but above the search prompt and footer in one-shot output) live here too, plus `render_table`
  (paint one table to a string, for tests) and `paint_dim`/`paint_dim_at`, the
  dim one-liners — the trailing status line flush left, including the watch-only
  quota pause line, an empty section's
  placeholder indented by `ROW_INDENT` so it lines up with the rows it stands in
  for.
  It also owns the watch frame's geometry: `compose(screen, body, bottom, rows,
  caret)` fills exactly `rows` rows — as much of the body as fits at the top,
  blank padding, then the bottom block glued to the last rows — and returns the
  row that block starts on. `paint_watch_frame` paints every enabled section
  into the body, then calls `compose` to keep the selected row visible.
  Help appears at the top of the scrolling body, so it cannot consume the
  entire viewport. The search prompt, status line, and footer stay pinned.
  Navigation, search counts, open, copy, and read operations include offscreen rows.
  Terminal height never removes sections or rows.
  The body is drawn through
  a `uncurses::buffer::View`, which clips without translating, so blitting it maps
  the first visible body row onto the top of the screen.
- `queue.rs` / `prs.rs` / `merged.rs` — per-section rows, sorting, `to_table`.
  `prs::build_rows(nodes, sort)` retains both `updated_at` and `created_at`;
  `prs::sort_rows` applies `OpenSort` and is shared with cache loading.
  Each row's PR number is the OSC-8 link (no separate URL column). The open-PRs
  columns are `[mark] [A] PR TITLE [BRANCH] THREADS FAIL RUN PASS`: `A` is the
  approval glyph, a conflicting PR prefixes its own `TITLE` with the red conflict
  marker (`status::conflict_marker`) instead of spending a column every other row
  would leave blank, `FAIL`/`RUN`/`PASS` are the check-run semaphore
  (always all three, dim when zero, colored when not) and `THREADS` the
  unresolved review threads (`100+` when the page was capped).
  `--branch` adds `BRANCH` to every PR table; `prs::without_drafts` backs
  `--no-draft`. The queue
  columns are `# [blank] PR TITLE [BRANCH] AUTHOR WAIT BUILD FAIL RUN PASS` (author truncated to
  `AUTHOR_WIDTH`), where `WAIT` is how long the entry has been queued (now −
  `enqueuedAt`) and `BUILD` is how long its speculative merge commit has been
  building — now − the earliest check-run `startedAt` in the commit's
  `statusCheckRollup.contexts` (`QueueEntryNode::build_started_at`), or `—` until
  a check actually starts running (still queued, or no speculative commit /
  checks). `FAIL`/`RUN`/`PASS` is the same check semaphore as the open-PRs table
  (`render::lamp_cell`), counting the speculative merge commit's checks from the
  rollup's own `checkRunCountsByState` / `statusContextCountsByState` aggregates
  (`QueueEntryNode::checks`), with unreported required checks added to `RUN`.
  `QueueRow::missing_required_checks` preserves that count separately in cached rows.
  The rollup is a single flat connection (cheap, and
  front-loads the real check runs, unlike `checkSuites` whose first entries are
  app integrations). The `Merge Queue` header also carries the queue-level ETA
  (`~11m to merge`, from `mergeQueue.nextEntryEstimatedTimeToMerge`) as a dim
  note. The
  merged columns are `[mark] [blank] PR TITLE [BRANCH] RELEASE MERGED` (no
  per-row glyph — every row there is merged — so a blank gutter cell keeps its
  left columns aligned with every other PR table), where `RELEASE` is the release
  that shipped the PR (a link to its release page), `—` when a complete lookup
  confirms it has not shipped, or `?` when an incomplete lookup cannot determine
  its release, looked up from the `commits::ReleaseMap`.
- `reviews.rs` — the Reviews view's rows/tables. `ReviewRow` (open: `glyph PR
  TITLE [BRANCH] AUTHOR UPDATED`, glyph = the `ReviewState`) via `build_open_rows`
  (de-dupes the searches, sorts by state rank then `updatedAt`) + `open_to_table`;
  `ReviewedMergedRow` (`glyph PR TITLE [BRANCH] AUTHOR MERGED`) via
  `build_merged_rows` + `merged_to_table`.
- `commits.rs` — "commits by me" counts for the next (unreleased) version and
  the last 4 stable releases (GitHub releases + compare REST APIs); best-effort,
  never fatal. `fetch` returns both the `CommitStats` (rendered as the "My
  Shipments" section: one left-aligned labelled count per bucket, each label a
  link — `upcoming` to the compare log (last tag → default branch), each release
  tag to its release page, with each shipped release's relative publish age in a
  trailing dim column) and a `ReleaseMap` (PR number → the release that
  shipped it, parsed from each commit subject's trailing `(#NNN)`, the squash /
  merge-commit convention) that annotates the merged section's `RELEASE` column.
  A compare range capped at 250 commits keeps its lower-bound `N+` count and
  marks the release map incomplete, so unmapped merged PRs show `?`; the cap is
  not a fetch issue and does not block cache saves or successful one-shot output.
  `--include-pre-releases` also counts prereleases (drafts are always skipped).
  Release tags are collected before any ranges are scanned, so a failed
  pagination request cannot change a comparison base. Completed buckets remain
  visible when another range fails. A failed or rate-limit-skipped bucket
  keeps its previous count, marked `stale`, when the previous stats were
  available and list the same tags in the same order and with the same release
  URLs (so a new release or a changed `--include-pre-releases` reuses nothing);
  otherwise it shows `unavailable` and the status line does not say `stale`.
  The upcoming bucket is kept only when the previous bucket links to the same
  compare URL as the current scan would (`compare/{latest tag}...{branch}`, or
  `commits/{branch}` with no tags); a failed default-branch lookup has no URL
  to match, so it is never kept. When the whole scan fails, the previous
  available stats are shown again, but marked `stale` only when they hold at
  least one count. The reuse happens in `FetchOutcome::reconcile`
  after the scan: it adds no requests, and `commits::fetch`, its order and its
  rate-limit stop are unchanged. Known limit: the predecessor of the oldest
  shown tag is not stored, so a changed predecessor (a release inserted below
  or removed) is not detected, and the oldest bucket may reuse a count for the
  old range. A rate-limit refusal ends the remaining scan. Incomplete
  release scans mark unmapped merged PRs `?`, not unshipped.
  The upcoming scan runs only when `fetch` receives a default branch;
  `lib::fetch` resolves and passes it only when fetching My Shipments. With
  shipments hidden, merged rows are fetched first and release ranges are scanned
  newest-first only until every displayed PR is mapped; an empty merged list
  skips release requests, while an unreleased PR requires the full scan. Watch
  reuses the Mine nodes from its batched merged search for this cutoff without
  fetching them again. Watch mode resolves the default branch when shipments are
  enabled, even if the initial tab is Reviews, and reuses only a successful
  resolution. A failed lookup leaves the upcoming bucket unavailable while
  shipped release counts and release-map data are still computed; the next
  scheduled refresh retries the lookup. When the whole shipment fetch also
  failed (a REST outage or `core` limit), the lookup failure is not reported
  separately, so the cached or previous upcoming bucket stays on the stale
  section. No compare request uses a guessed
  branch. In watch mode, the REST shipment scan runs every second Mine refresh;
  `Ctrl-R` forces it immediately. Cached shipment counts and release annotations
  show an age while newer Mine data is displayed; only a fetched Mine section
  or an available shipment scan counts as newer data.
- `changes.rs` — `Tracker`/`Changes`: bell + highlight detection (Mine view).
  Each refresh's diff drives the bell and is accumulated into `App::unread`;
  every repaint uses those session-only markers until `r`/`R` clears them.
  An unknown Mine merged baseline stays silent on recovery while open-PR status
  changes remain tracked.
- `nav.rs` — watch-mode row navigation + search: `groups(view, &Sections, query, visible)`
  is the matching rows' `Target { number, title, url }` values bucketed by rendered section;
  `number` is `Some(PR number)` for PRs and `None` for shipments, so marking read
  uses the same filtered, visible selection as open and copy.
  `targets_visible` is that flattened (PR rows → the PR; shipments → the release /
  compare log; url-less rows skipped) so a selection index lines up with the
  rendered rows. `section_at_visible(…, index, visible)` is the one group holding
  `index` (what `Y` copies and `Shift+Enter` opens; an empty section holds no
  index, so index 0 means the first non-empty one),
  `filter(&Sections, query)` clones the matching rows for rendering
  (same per-row haystack — number/title/branch/author/tag — so rows and targets stay in
  lockstep), `moved` advances the selection cursor by a `nav::Move` (the
  input-agnostic movement type — `lib.rs::classify` maps keys onto it; lazy:
  `None` until the first move, `Bottom` enters at the last row). Refreshes and
  resizes restore the same selected URL when it still exists. `Target::format`
  substitutes `{title}` and `{url}` only in the template, not in inserted values.
  Titles are full PR titles, release tags, or `upcoming`.
- `open.rs` — `open::url` opens a URL in the default browser via the platform
  opener (`open` / `xdg-open` / `rundll32 url.dll,FileProtocolHandler`), spawned detached; rejects
  non-`http(s)` URLs; no new dep. Command construction is tested without opening
  a browser, including on Windows.
- `resume.rs` — normalizes the startup arguments into an OSC 7577 command with
  the resolved repo and active view, then reports it through `Program`.
- `clipboard.rs` — `clipboard::copy` sets the clipboard with the OSC 52 escape
  (`ESC ] 52 ; c ; <base64> BEL`) written straight to stdout, plus the ~15-line
  base64 encoder it needs. No dep, no subprocess, and it reaches the clipboard of
  the terminal you're *looking at*, so it works over SSH; the terminal has to
  support it (tmux needs `set -g set-clipboard on`) and silently ignores it
  otherwise, hence the "copied N links" wording.
- `cache.rs` — per-repo on-disk cache of the last `Sections` under
  `$XDG_CACHE_HOME/prowl` (so the watch dashboard paints instantly on startup).
  Loading re-sorts My open PRs using the current `--sort-open` value rather
  than the order saved by a previous run. Caches from before missing required
  checks were included in the queue's `RUN` and stored separately are invalidated.
  The cached Reviews cap total is stored with `Sections`; the cache version is
  bumped when this field is added.
- `timefmt.rs` — `chrono` helpers (local clock, `mergedAt` ages, since-date).

`run()` loads CLI/config settings, then creates a
`uncurses::terminal::Terminal::stdio()`; interactivity is
its `is_terminal().1` (output a TTY?). When the output is **not** a TTY (piped,
redirected), `render_once` paints the dashboard onto an offscreen `TextBuffer`
sized to its content (a generous `height_bound` + `bottom_bound`, then cropped to
the painted height), and `encode_with`s it to the terminal's output (`Terminal::output`)
using the **detected** color `Profile` (`Profile::detect_from`), so it's colored on
a TTY and plain when piped. Interactive `--once` instead runs `run_once_interactive`:
an *inline* `Program` (raw mode, hidden cursor) shows a `Loading...` frame while the
fetch runs on a background thread, so keystrokes don't echo and `q`/`Esc`/`Ctrl-C`
aborts mid-fetch; on success the dashboard replaces the frame and is left inline
(`Program::finish` doesn't wipe an inline surface). Otherwise the same `Terminal` is
moved into `App::start` → `Program::new(terminal)`. The watch redraw and the inline
one-shot frame share `render_dashboard`, which has two layouts: **pinned** (the
watch, in the alternate screen) fills the terminal, scrolls the body under a
bottom block glued to the last rows, and **unpinned** (the inline one-shot) sizes
the surface to the content and crops to the painted height.

The interactive watch is `lib.rs::App`, following the uncurses example **`App`
pattern**: the struct owns the `uncurses::Program` plus all dashboard state, and
`run()` does `let mut app = App::start(terminal, ...)?; let result = app.run();
app.stop()?; result`. `start` builds the screen from the `Terminal` and brings it
up (raw mode, hidden cursor, keeping the terminal's detected color profile), then
paints the startup frame: a cached dashboard if one exists (entering the alt screen
straight away), otherwise an **inline** `Loading...` frame. `run` loops fetch →
paint → wait, resolving `me` on the first fetch and the default branch only if
shipments are enabled, and returning `Ok(())` on a quit key. Each fetch asks
`Schedule::next` which views are due (a `Ctrl-R` from the wait makes both due). The first live paint
calls `enter_alt` (once), which drops the inline frame to
zero rows and switches to the alt screen — so loading looks like ordinary command
output before the dashboard takes over the screen. `stop` consumes the app and calls
**`Program::finish`** (the idiomatic teardown: exit alt-screen, show cursor, leave
raw mode). Because the caller always runs `stop`, the terminal is restored on
every path — a clean quit, a `?`-operator error, or a failed first paint (`start`
calls `stop` itself before bailing). Each frame is painted by `redraw` →
`render_dashboard`, which uses `paint_watch_frame` once `in_alt` is set: `paint_body` and
`paint_bottom` each paint into their own `TextBuffer`, and `render::compose_scrolled`
places them. The renderer's line-scroll capabilities (CSR/SU-SD/IL-DL) need no
stripping: uncurses gates scroll detection on `scroll_optimize && sync_output &&
fullscreen`, so a scroll — which moves full rows, including the pinned bottom
block — is only ever emitted inside a frame the terminal confirmed it presents
atomically. The managed area is **never** refitted per frame — that would
re-query the terminal on every redraw (and, before uncurses 0.0.2, forced a
clear + full repaint: the screen erased and rewrote itself every frame instead
of the renderer emitting a diff, which is what flicker looks like). It is sized
in exactly two places. `autoresize` is called once, in `enter_alt`: it is the
only call that queries the terminal for its row count, which is needed right
after the inline frame is collapsed to zero rows, and it fits the area to the
whole window — correct precisely because we just took the alt screen. A resize
event instead carries its own dimensions, so `Action::Resize` / `SearchAction::
Resize` call `Screen::resize` with them and skip the query; `Screen::resize`
re-establishes the area whatever the size, so even a same-cell-size resize
fully clears stale column positions; inline (the loading frame, before `in_alt`)
the reported height is the *window's*, so the managed area keeps its own height
and follows only the width. `Program::init` does not
probe the terminal, so `App::start` (the watch only; interactive `--once` sends
no queries) builds a `Probe` through `Probing`. It requests synchronized output,
grapheme clustering, in-band resize, Kitty keyboard, and conditional RGB/Tc
support, plus ambiguous width when the terminal is at least three columns wide.
It skips RGB/Tc when color is disabled, and skips terminal-name and
modifyOtherKeys queries, whose answers are unused.
The screen writer is flushed after the queries, and the width probe updates its
cursor tracking and invalidates the erased cells.
`handle_event` passes every event to the record and detects the batch's final
Primary DA reply. It then applies the record once with `Program::apply_defaults`
and repaints, since text measured before adoption keeps the old width policy.
The DECRPM 2026 answer is what
enables **synchronized output**, so a frame that clears first (a resize) is
presented atomically rather than seen half-drawn. The same query also adopts
grapheme clustering, in-band resize, and the measured ambiguous width where the
terminal supports them. Terminal.app true color is detected from the environment
at startup, including for `--once`. `App::stop` reads outstanding probe
replies and the initial in-band resize reports expected after adoption or
resume for up to 300 ms. It does not apply capabilities during teardown. Resize
events have no request ID, and replies that arrive after the wait can still
reach the shell as typed input.
In watch mode, a `KittyKeyboardEnhancements` reply makes `handle_event` enable
`DISAMBIGUATE_ESCAPE_CODES` through `Program::set_kitty_keyboard`, so terminals
that support it report `Shift+Enter` separately. `Program` reapplies those flags
across screen switches and suspend/resume and clears them during teardown.
Terminals without modified-Enter support retain ordinary Enter behavior. The
default bracketed-paste mode remains enabled so pasted text cannot trigger
normal-mode shortcuts; the UI ignores paste events. The
loop uses `poll_event` with
the interval as the timeout. Keys are classified into an `Action` (or, while the
search prompt is open, a `SearchAction`) with `Key::matches`, which is
**case-sensitive** — case-insensitive bindings must list both cases (`["q", "Q"]`).
General bindings also match keypad keys, so keypad Enter and Shift+Enter follow
the same actions as the main keyboard.
Reported key repeats arrive as `KeyPress` events and follow the same bindings
and search-editing rules as other key presses.
`Ctrl-R` refreshes now; `r` marks the selected PR as read and `R` marks all as read.
`Tab` switches view, `?` toggles help, `/` opens search, `Enter`
opens the selected row, `Shift+Enter` opens its section, `y`/`Y` copy links,
the movement keys drive the cursor,
`q`/`Q`/`Ctrl-C` quit (`Esc` clears the filter, or quits when there is none),
`Ctrl-Z` suspends/resumes, `Resize` repaints. Watch interaction state lives in
`Ui` (view, help, selection, scroll, search, branch); unread markers use
`App::unread`. `ctrlc` handles external SIGINT/SIGTERM/SIGHUP by asking the event
loop to stop; the owning `Program`
still performs all teardown through `finish`.

## Key behaviors

- **Approval glyph:** a double check (`nf-fa-check_double`, `U+EE29`; ASCII `Y`)
  when GitHub's `reviewDecision` is `APPROVED`, meaning all required reviews are
  approved. Otherwise a single check (ASCII `y`) when any reviewer's latest
  opinionated review is `APPROVED`, even if more approvals are required or another
  reviewer requests changes. With no approval, show the pending glyph (ASCII `n`).
  A null or missing decision, including repos without required reviews, never
  upgrades a single check. CI, unresolved threads, conflicts, and the bell's
  coarse status key remain separate.
- **Conflict marker:** a conflicting PR (`mergeable: CONFLICTING` or
  `mergeStateStatus: DIRTY` — the two are computed by the same job and one can
  land first) prefixes its title with a red marker; nothing else marks the
  title. Being blocked on reviews, required checks, a stale base, or draft
  status is the approval glyph's, the semaphore's, or the dimmed PR number's
  job.
- **Check counts** come from the rollup's `checkRunCountsByState` /
  `statusContextCountsByState` aggregates, so they're exact and unpaginated —
  no phantom zero-run check suites and no truncated page to compensate for.
  In My PRs and Merge Queue, `RUN` also includes required checks that have not
  reported on the relevant commit (PR head or speculative merge).
  Required context names come from the actual base branch's classic protection
  and active repository/organization rulesets. The refresh seeds the default
  branch's first rules page from the combined Mine-and-queue request, the queue
  request, or the Mine request, depending on enabled sections; remaining pages
  are fetched only when an enabled PR section uses that ref. Other base refs
  are fetched in GraphQL batches of up to five, once per distinct base ref per
  refresh across My PRs and Merge Queue. Each ref's active-rule pages use an
  independent cursor. All reported required checks are paginated before counting missing ones, so a
  queued, running, failed, or passed check is not also counted as missing. This
  applies with and without `--required`, including commits with no rollup. Queue
  entries without a speculative commit count all expected checks in `RUN`;
  missing checks do not start `BUILD`.
  With `--required`, prowl follows those contexts page by page in a second
  batched GraphQL query and uses each context's `isRequired(pullRequestNumber:)`
  value for both the semaphore and the merge queue's BUILD start.
  In watch mode without `--required`, context results are memoized for
  the session by PR number, commit ID, base-ref ID, and rule identity. The
  identity includes classic contexts and each active required-check context's
  `integrationId`, so a new head, speculative queue commit, retarget, added
  check, or changed integration is fetched again. A complete result hits on
  that key alone. An incomplete result (a required check that never reports,
  such as a skipped workflow) also stores the commit's per-state rollup counts
  and hits only while they stay the same, so any count change is fetched
  again. Counts only detect change; they never prove completeness. Memo hits
  do not replace fresh rollup counts. One-shot and
  `--required` always fetch contexts; the memo is not written to the disk cache.
  Known risk: a deleted check run can remain treated as reported until its
  target or rule identity changes, and a stored incomplete result is wrong if,
  within one refresh interval on the same commit, a required context appears
  while another context in the same state leaves the rollup (the counts match).
  The next head, retarget, rule change, or count change corrects it.
  `STALE` lights no lamp (it neither blocks nor runs).
- **Status precedence** (the bell key only): `conflicts > fail > running > pass
  > none`.
- **Sorting:** My open PRs by `updatedAt` desc by default; `--sort-open created`
  (or `sort-open created` in config) uses `createdAt` desc instead. Both use PR
  number desc for ties and put missing timestamps last. The chosen order is
  also sent in the GitHub search, across five-PR pages, and reapplied to
  cached rows at startup. It does not affect any other section:
  merged PRs by `mergedAt` desc;
  queue by `position` asc. Reviews by review-state rank (Awaiting → ReReview →
  Updated → Reviewed) then `updatedAt` desc; reviewed-and-merged by `mergedAt` desc.
- **Queue dedup:** a PR of mine that's in the merge queue is shown only in the
  Merge Queue section, not the open-PRs list (`prs::without_queued`, applied at
  layout time only while the queue section is enabled, so `--only mine` still
  lists it). It drops only PR numbers present in the displayed queue rows, so
  rendering and `nav` agree; a PR with a `mergeQueueEntry` that a stale or
  missing queue lacks stays in My PRs and selectable.
- **Drafts:** `--no-draft` hides draft PRs from both the Mine open-PRs list and
  the Reviews list (`prs::without_drafts` / `reviews::without_drafts`). It also
  adds `draft:false` to the Mine open search (`model::mine_search`), so drafts
  do not use search pages or required-context lookups. The row filter stays, so
  cached rows and a search that ignores the qualifier give the same output.
  Without `--no-draft` the search string is unchanged. The Reviews searches do
  not use the qualifier.
- **Views / Tab:** two views, `Mine` (default) and `Reviews`, selected for
  one-shot output with `--view` and toggled live with `Tab`. While watching,
  `lib.rs::Schedule` fetches the active view on every refresh and the inactive
  view on every second refresh (`Schedule::INACTIVE_EVERY`), so after a
  successful fetch its data is at most two intervals old unless quota pauses
  automatic refresh. A view with a failed
  section is not marked fetched, so the next refresh retries it and its age
  stays that of its last successful fetch; a partial-data warning still counts
  as fetched. A failed shipment scan (REST) does not count: the Mine view's age
  follows its GraphQL sections, and shipments keep their own age note. The
  first refresh, including after a cached start, and every
  `Ctrl-R` refresh fetch both views. The opt-in `max-quota-usage` policy pauses
  whole scheduled watch refreshes while observed core or GraphQL usage exceeds
  the threshold. A paused tick does not advance the schedule or replace data.
  Startup and Ctrl-R bypass this soft limit but not hard cooldowns. Automatic
  refresh resumes at the next interval after reset, or after a forced refresh
  reports lower usage. The pinned status shows exact usage and reset values;
  the footer says `^R force` while paused and `^R refreshing` during a fetch.
  One-shot output and login are unaffected. A refresh that skips a view keeps
  that
  view's sections, section errors, and warnings
  (`FetchOutcome::merge`), so Tab switches instantly from `last_good` with no
  request; the next refresh fetches the newly active view. When the shown view
  was fetched before the other, a dim `updated 6m ago` status line
  (`Schedule::age_note`) shows its age. When both views are due and My PRs,
  Merge Queue, or My merged PRs is enabled, the Reviews searches and the enabled
  Mine sections (first Mine page, queue, Mine merged) share one request; the Mine
  merged search appears once when enabled. Otherwise Mine
  merged is fetched with the first Mine request when that view is due, and
  Reviews fetches only its open review searches and reviewed-and-merged search.
  `--once`/piped fetches only the
  selected view.
  The REST shipment scan has its own cadence in the same schedule: it runs
  every second attempted Mine refresh, even while a Mine section keeps
  failing, and `Ctrl-R` forces it. When the merged search fails in a scan
  refresh, the watch keeps that scan's release map (`App::unapplied_releases`,
  session-only) and builds the next merged rows from it, with no extra REST
  scan. A failed or incomplete scan keeps the saved map: fresh entries are
  overlaid on it, the result stays incomplete so unmapped PRs show `?`, and
  the release metadata line reads `stale` when saved tags fill rows. Cached shipment counts
  and release annotations show their age; otherwise an unmapped PR stays `?`
  until the next scan. A top tab strip marks the active view.
- **Review state:** each open review row is `Awaiting` (requested, not yet
  reviewed by me), `ReReview` (requested again after I reviewed: a requested
  PR with a review of mine), `Updated` (I
  reviewed; last commit `committedDate` > my latest review `submittedAt`), or
  `Reviewed`. `--review-scope` picks the requested search: `all` →
  `review-requested:<me>` (me + my teams, default), `direct` →
  `user-review-requested:<me>` (only me). Both review searches exclude my own
  PRs (`-author:<me>`), and the `reviewed` search also excludes the same
  qualifier as `requested`, so the two never overlap. A re-request outside the
  first 50 `requested` nodes is not shown, and is never shown with a wrong
  state. If
  either 50-node search is capped, the Reviews header shows the fetched unique
  row count and the total (`requested.issueCount + reviewed.issueCount`);
  this cap is not a fetch error. The total includes drafts, also with
  `--no-draft`, because the Reviews searches do not use `draft:false`. During a
  `/` search, the first number counts the matching rows.
- **Bell:** rings once per refresh when a PR of mine merges or an open PR's
  status changes (keyed by PR number, so re-sorting / new PRs / title edits do
  not ring). The open-PR and merged baselines arm the bell independently
  (`lib.rs::Armed`, `lib.rs::track_changes`): each arms after a refresh that
  replaced it with trusted live data (no Mine issue for open PRs, no Merged
  issue for merged PRs, warnings included). Until then that baseline's changes
  are silent, so a cached start with a partial first refresh never rings for
  changes made while prowl was closed, and a repeated warning in one section
  does not silence the other. Changed rows get a `▸` marker. Bell
  and change markers track the **Mine** view only (the Reviews view conveys
  state through its per-row glyph instead). While Reviews is active, Mine
  changes are detected when the Mine view is next fetched (at most two
  intervals). `bell false` in config or
  `--bell=false` disables it; explicit CLI values override config.
  `--no-bell` remains supported and cannot be combined with an explicit `--bell`.
- **Unread markers:** `App::unread` accumulates refresh diffs for the current
  session; every redraw uses it, including navigation, search, view changes,
  resize, and failed refreshes. Only new diffs drive the bell, not outstanding
  unread markers. `r` clears both status and merge markers for the selected PR
  through `Ui::mark_read`, using the same visible targets as open/copy; no
  selection or a shipment is a no-op. `R` clears all unread markers from either
  view, including filtered/hidden PRs. Neither action moves the selection.
  New events mark the PR again. Markers are not saved to the cache.
- **Resilience:** a failed API call keeps the last good data, shows a dim error
  line, and does not ring. Fetches return each section's result independently:
  successful sections use current data, while failed sections keep their last
  available data and show `stale`, or show `unavailable` on a cold fetch. The
  per-section error lines remain visible through navigation and copy/open
  messages. Release-stat failures also mark merged release metadata; known
  release annotations are retained while fresh merged PR rows still render.
  Partial shipment scans retain completed buckets and keep the previous count
  of a failed bucket (marked `stale`) under the tag-list rule in the Commits
  section; without one, the bucket is `unavailable`. Unknown release lookups
  render as `?`. Partial fetches do
  not write the cache, so degraded data is never saved as a fresh snapshot.
  Capped compare ranges keep lower-bound counts and incomplete release maps
  without becoming fetch issues.
  GraphQL responses with usable data and errors keep their rows and show a
  `partial data` warning in the affected section and status line. Warnings do
  not replace the section with stale data or change bell and unread tracking.
  A null `repository` or `mergeQueue` with an error at `[repository]`,
  `[repository, mergeQueue]` or no path is a failed Merge Queue section, in the
  queue-only request and the combined one alike, so `--once --only queue` exits
  non-zero and watch keeps the retained rows.
  One-shot output succeeds with warnings and exits with an error only when a
  section failed. If a section first becomes available after a cold failure, it
  seeds change detection without reporting historical merges as new.
  After a rate-limit signal, the client rejects calls
  to the limited resource locally until the server's reset or retry deadline,
  with an error naming that time. An identified secondary limit without a
  deadline uses GitHub's documented one-minute minimum. Interval and manual
  refreshes use the same gate; there are no automatic retries, sleeps, or new
  refresh timers. The next call after expiry proceeds normally. Cooldowns are
  shared only by clones of that client, not persisted or shared across processes.
  A REST core limit at startup does not block identity: see `me()` above, and
  the watch reuses the resolved login on later refreshes.
- **Navigation / open:** a lazy selection cursor (`nav`, watch only) — `None`
  until the first movement key, then the chosen row is painted with the
  selection background (`status::SURFACE`) edge to edge across the full width
  (`render::highlight_row`, applied once the body is painted) — no caret glyph,
  so the change marker still shows through, and the custom shipments painter is
  covered for free. `j`/`k` (or the arrows) move one row, `g`/`G` jump to
  first/last,
  `Ctrl-D`/`Ctrl-U` half a page (sized from the screen height); Enter
  opens the selected row — the PR, or a shipments release / the upcoming compare
  log — via `open::url`. Resize preserves the selected URL at every size. Every row
  across all sections of the active view is one
  target (`nav::targets_visible`, in render order); switching views drops the cursor and
  a refresh preserves its URL when that row still exists. `--once`/piped
  output has no selection.
  `Shift+Enter` opens the selected section, or the first non-empty section with
  no selection. `Ui::targets` shares the row/section selection with `y`/`Y`,
  including search and offscreen rows. `Ui::open_links` opens in display
  order through the platform opener; the first failure stops the remaining
  opens and names the failed URL in the status line. Success leaves selection
  and unread markers unchanged. In the search prompt, `Shift+Enter` only applies
  the filter, like Enter.
- **Copy:** `y` copies the selected row's link, `Y` every link of the section the
  cursor is in (`nav::section_at_visible`) as a markdown list (`- <link>` per line, no
  trailing newline). `--link-format` controls each link, defaulting to `{url}`;
  `[{title}]({url})` produces Markdown links. Substitution is literal, with no
  Markdown escaping; other text is unchanged. `Ui::copy_text` builds the payload
  for both commands, and `App::copy_links` sends it to the clipboard.
  Both honor the active search filter, so `Y` copies only the
  visible matches; with no cursor yet `Y` takes the first non-empty section. The
  outcome ("copied N links", or a `copy failed:` error) lands on the same dim
  trailing line as a refresh error and is cleared by the next refresh. Copying
  leaves the selection where it is, so the copied row stays highlighted and the
  cursor is ready for the next move. Watch mode
  only — `--once`/piped output has no keys.
- **Search / filter:** `/` opens a search prompt (`Ui.searching`); typing filters
  the rows live (case-insensitive substring over number/title/branch/author/release
  tag), Enter applies the filter and returns to the list, Esc (or a lone Esc from
  the list) clears it — and with no filter to clear, Esc quits. While the prompt
  is open, `classify_search` appends the full `Key::text` value, preserving case
  and composed input. Keys without text use `Key::matches` / `matches_any` for
  Backspace, Enter / Shift+Enter, Esc, Ctrl-C, and Ctrl-Z; other keys are ignored.
  Outside the prompt, keys are normal-mode actions (`classify`).
  `nav::filter` produces the rendered rows and
  `nav::targets_visible(…, query)` the navigable ones from the **same** predicate, so the
  caret/open track the visible matches; the selection resets on each edit. The
  prompt uses the **terminal's own cursor**: `paint_search_prompt` returns the
  caret cell, `paint_dashboard` passes it up only while `searching`, and
  `render_dashboard` stages it with `Screen::set_cursor_position` (declarative —
  `render` re-applies it every frame) or `clear_cursor_position`. `App` tracks
  `cursor_shown` and only calls `show_cursor`/`hide_cursor` on a transition,
  since both always emit DECTCEM. Watch mode only.
- **Cache:** on a watch start, prowl paints the cached `Sections` immediately
  (entering the alt screen straight away), seeds change-detection from it
  so the first live refresh highlights what changed while prowl wasn't running,
  but stays silent (no startup bell, even when the first refresh is partial).
  A refresh writes the cache only when all
  enabled section fetches succeeded; partial data remains in memory only. With
  no cache it shows an inline
  `Loading...` frame and enters the alt screen only once the first fetch lands.
  `--no-cache` skips both read and write.
- **Terminal:** the watch runs on a `uncurses::Program` in the alternate screen
  with the cursor hidden (it reappears only in the search prompt); raw mode means stray keystrokes never garble the
  dashboard or spill into the shell. `Ctrl-R` forces a refresh now; `r`/`R`
  marks the selected PR/all PRs as read; `Tab` switches
  view; `?` toggles the help legend (contextual to the active view —
  approval glyphs and the conflict marker for Mine, review glyphs for Reviews — hidden by
  default, rendered at the top of the scrolling body; `--no-help` only affects
  one-shot/piped output). The movement keys (`j`/`k`, arrows, `g`/`G`,
  `Ctrl-D`/`Ctrl-U`) drive the selection cursor, Enter opens it, `Shift+Enter`
  opens its section, `y`/`Y` copy it
  (row / whole section), and `/` filters.
  `q`/`Q`/`Ctrl-C` quit (as does `Esc` with no filter applied) and `Ctrl-Z`
  suspends/resumes. The bottom block — search prompt, error line,
  footer — is **pinned** to the last rows of the screen (`render::compose`).
  The full body scrolls vertically to keep the selected row visible.
  Every enabled section remains available, including both reviews sections.
  Queue entries retain position order. Optional columns still adapt to width;
  mandatory columns clip at very narrow widths. No minimum size check replaces
  the dashboard. One-shot and piped output retain the full content height.
  The only persistent
  bottom line is the footer
  (`^R refresh (every 5m) - tab switch view - enter open - r/R read - y copy - / search - ?
  help`), which carries the refresh interval and progressively removes
  low-priority labels/hints to fit narrow widths instead of clipping; a failed refresh adds a dim
  `error: …` line above it (the same slot a copy's `copied N links`
  confirmation uses). While a fetch is in flight the footer reads `^R refreshing` with the
  `^R` glyph dimmed. Every fetch (and the one-time `me` and optional
  default-branch resolution) runs on a **detached background thread** and
  returns over a channel; the main
  thread only polls input and paints, so network I/O never blocks the UI —
  navigation, search, `r`/`R`, `Tab`, `?`, resize and suspend stay live mid-refresh and
  **quit is instant** (a quit abandons the in-flight request, which is reaped at
  process exit). The terminal is restored on every exit path by `App::stop`
  (`Program::finish`), which the caller always runs after `App::run`; external
  SIGINT/SIGTERM/SIGHUP use the same cooperative path. Pinned staging buffers
  inherit the live screen's grapheme and East Asian width policy.
- **Interactive `--once`:** `run_once_interactive` brings up an *inline* `Program`
  (raw mode, hidden cursor) and paints a `Loading...` frame while the fetch runs on
  a background thread, so keystrokes don't echo and `q`/`Esc`/`Ctrl-C` aborts the
  fetch instantly. On success the dashboard replaces the frame and is left inline in
  the terminal; on abort the frame is wiped. `Program::finish` restores the terminal
  on every path. Piped/non-TTY output keeps the plain `render_once` encode path.

## The GraphQL queries + REST (see `model.rs` / `commits.rs`)

- Merge queue: when My PRs and the queue are both enabled, the first Mine request
  includes `mergeQueue @include(if: $includeQueue)`; `--only queue` shares the
  combined request when both watch views are due, and otherwise keeps its
  separate queue request. `repository.defaultBranchRef` returns the default ref
  ID, classic
  required contexts, and its first active-rules page.
  `repository.mergeQueue.entries` (vars `owner`, `name`) returns each entry
  carrying `headRefName`, `enqueuedAt` (WAIT) and
  `headCommit.statusCheckRollup.contexts`
  check-run `startedAt` timestamps (BUILD = now − the earliest) plus that same
  connection's `checkRunCountsByState` / `statusContextCountsByState` aggregates
  (the FAIL/RUN/PASS semaphore), plus the queue-level
  `nextEntryEstimatedTimeToMerge` (the header ETA). Each entry's PR carries
  `baseRef { id }`; required-context discovery and pagination are shared with
  My PRs, using the queue entry's `headCommit` to count missing checks. When
  the queue is off, the first Mine search page requests the same default-branch
  rules fields.
- Open PRs: the first Mine request also selects the merge queue when its section
  is enabled; later Mine pages do not. `search(is:pr is:open author:<me>)`
  (plus `draft:false` with `--no-draft`), five
  per cursor page, with `mergeable`,
  `mergeStateStatus`, `reviewDecision`,
  `latestOpinionatedReviews(first: 100) { nodes { state } }`,
  `mergeQueueEntry`, `headRefName`, `updatedAt`, `createdAt`,
  `reviewThreads(first: 100) { totalCount nodes { isResolved } }` (no unresolved
  aggregate exists, hence the page + a `+` when capped), and the last commit's
  `statusCheckRollup { contexts(first: 1) { checkRunCountsByState
  statusContextCountsByState } }` — the aggregates only, no context nodes.
  `baseRef { id }` identifies each actual target branch. A paginated query
  batches up to five refs to read `refUpdateRule.requiredStatusCheckContexts`
  and active `rules.parameters.requiredStatusChecks`, with an independent
  cursor per ref. When any checks are expected (or `--required` is set),
  five-commit batches read all contexts,
  including their names and `isRequired`, to identify unreported required checks.
- Merged: `search(is:pr is:merged author:<me> merged:>=<since>)` with
  `headRefName` and `mergedAt`
  (fetched `sort:updated-desc`, since search can't sort by merge time, then
  re-sorted by `mergedAt` for display). The first Mine request carries it as
  `mineMerged`: the combined queue-and-Mine request, the queue request when My
  PRs are hidden, Mine page 1 when the queue is hidden, or the combined
  two-view watch request (also with `--only merged`). A standalone merged
  request is used only when no Mine, queue, or two-view watch request can carry
  it. It also fetches `author` (used by the
  reviewed-and-merged section; the Mine merged section ignores it). An alias
  error affects only that section; a request-level failure reports each section
  included in that request.
- Reviews uses one POST. All three query paths include `requested: search(is:pr
  is:open <scope>:<me> -author:<me>)` and `reviewed: search(is:pr is:open
  reviewed-by:<me> -<scope>:<me> -author:<me>)`, each returning `issueCount`
  and up to 50 nodes. The two searches do not overlap. They carry `author`,
  `headRefName`, last commit `committedDate`, and
  `reviews(author:<me>)` `submittedAt`s. The Reviews header shows
  `<fetched unique rows> of <requested issueCount + reviewed issueCount>` when
  either search is capped (the total includes drafts; during a `/` search the
  row count is the matching rows). `REVIEWS_QUERY`
  also includes reviewed-and-merged; `WATCH_MINE_REVIEWS_QUERY` includes the
  Mine-merged alias when enabled. The Reviews-only query has only the two
  open-review searches. When both watch views are due, the combined Mine
  request carries the Mine-merged alias once when enabled.
- Reviewed & merged: `search(is:pr is:merged reviewed-by:<me> -author:<me>
  merged:>=<since>)`, aliased into the Reviews request with the configured
  merged limit.
- Commits section: REST `GET /repos/.../releases`, `/compare/a...b`, `/commits`.
  The upcoming range (latest tag → default branch, or all of the default
  branch without a tag) is fetched only while My Shipments is shown. When
  shipments are hidden, the release scan used for merged `RELEASE` cells stops
  after all displayed PRs are mapped; an unmapped row keeps the full scan.
  Repeated GETs use the `github::Client` ETag cache; `304` responses preserve
  the parsed shipment data without reducing the HTTP request count.

## Build / test / lint

```sh
cargo build                                  # must be warning-free
cargo clippy --all-targets -- -D warnings    # must be clean
cargo fmt --all --check                      # must be formatted
cargo test                                   # offline, fixture-based
```

`lib.rs` opts the crate into `#![warn(clippy::pedantic)]` with a curated block of
`#![allow(...)]`s (each justified) for the lints that are noise for a small
bin-plus-test-lib — so `clippy -D warnings` still runs pedantic and new pedantic
findings fail CI.

CI (`.github/workflows/build.yml`) runs fmt/clippy/build/test (the `build` job)
and `cargo audit` for dependency advisories (the `audit` job) on push and PRs.
The build follows the latest stable Rust, including new Clippy lints. The audit
job installs `cargo-audit` with `cargo install --locked` and runs it directly
with read-only `contents` permission. It fails on vulnerabilities, while
informational warnings such as unmaintained crates stay visible in the log
without failing the job. It does not use the Checks API, which returned
intermittent 404s through `rustsec/audit-check`.
The `windows-opener` job runs the standalone opener module tests on Windows.

## The README screenshot

`task screenshot` regenerates it. `examples/demo.rs` builds a fake `Sections`
(made-up repo, PRs and authors; timestamps relative to now) and prints it
through the real `render_to_string` — the same painters `--once` uses — so the
shot can't drift from the layout, which is why `Sections`, `Ui` and
`render_to_string` are
`pub`, same as everything else the offline tests reach. `demo -- scroll` and
`demo -- reviews scroll` use `paint_watch_frame` to show top/bottom eight-row frames.
`demo -- mouse` feeds row clicks, link clicks, and wheel events through
`Ui::mouse_event`, then prints the resulting state and frame without a browser launch.
`demo.tape` shoots it
with [vhs](https://github.com/charmbracelet/vhs) (Nerd Font, Catppuccin Mocha;
the trailing `Sleep` is required or vhs exits before writing the file), and the
task uploads `demo.png` to GitHub's CDN and rewrites the `<img>` URL in
`README.md`. `demo.png` is gitignored — no binary in the repo. An uploaded asset
only goes public once its URL appears in a comment/issue/PR body (a commit that
references it does *not* count), so the task posts and deletes a commit comment,
then polls the URL anonymously until it answers 200.

## Releases

`task release` cuts one: `svu next` picks the version, writes it to
`Cargo.toml`, refreshes `Cargo.lock`, commits (`chore(release): vX.Y.Z`), tags,
pushes, and watches the workflow run. It only runs from a clean `main`.

Tag `vX.Y.Z` → `.github/workflows/release.yml` runs **GoReleaser Pro**
(`.goreleaser.yaml`). The config `includes:` shared snippets from
[`caarlos0/goreleaserfiles`](https://github.com/caarlos0/goreleaserfiles)
(changelog/release and notarization) and publishes: archives, nfpm/
homebrew-cask packages, the npm package `@caarlos0/prowl`, SBOMs, and a
cosign-signed checksum. `snapshot.yml` builds a snapshot on pushes/same-repo PRs.
Required secrets: `GORELEASER_KEY`, `APP_PRIVATE_KEY` (with the `APP_CLIENT_ID`
variable for Homebrew tap pushes), `NPM_TOKEN`; `MACOS_*` enable optional macOS
notarization.

Tests are offline: JSON fixtures under `tests/fixtures/` (real captures + a
crafted queue) drive parsing → rows → render in `tests/parsing.rs`, plus
per-module unit tests. `tests/config.rs` exercises startup config paths, errors,
and help/version without network calls. No network in tests: to pin the
requests a fetch path sends, build the client with `github::fake::client`
(canned JSON by `METHOD /path?query`) and assert its request log. Fixtures can
replace status, headers, and body with `set_response`, and control time with
`set_now`. The log counts dispatches after the cooldown gate and records
conditional request headers, not all
`Client::get`/`graphql` calls or wire requests (ureq can follow redirects).
Fixtures exercise the common response/error/gate path without sockets; they
do not measure production quota savings or GraphQL point costs.

## Conventions

Conventional Commits with scope, one logical change per commit, signed off
(`git commit -s`). Merge (never rebase) when integrating `main`. Keep it simple;
verify before fixing. See `CONTRIBUTING.md`.
