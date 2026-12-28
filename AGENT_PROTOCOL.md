# Agent-first protocol

Use `--agent` when a caller needs the canonical machine contract. The profile emits JSON on stdout, keeps diagnostics out of stderr on successful requests, and emits versioned structured errors on stderr. `--ndjson` selects the NDJSON stream contract and also selects the `docsight.agent/v2` error envelope for failures; successful stdout still contains only stream records.

Discover the current command surface before selecting an operation:

```text
docsight --agent capabilities
```

The result declares the `docsight --agent` invocation prefix and a structured sandbox policy. The policy lists the platforms on which isolation is implemented, the enforced controls, and the explicit behavior on unsupported platforms. Each command capability includes its canonical `invocation` grammar, supported document formats, bounded-output support, emitted `ndjson_events`, and its `result_schema` when a dedicated public schema exists. `ndjson_events` is empty only when `ndjson` is false. An agent does not need to parse human help text to plan a supported call. For untrusted input, insert the declared sandbox flag after the invocation prefix only when the current platform appears in `supported_platforms`; otherwise stop because unavailable enforcement fails closed rather than silently running without isolation.

`completions` and `update` are advertised for complete command-surface discovery but are human-only utilities. `completions` emits shell source and `update` interactively checks GitHub Releases and replaces the executable after checksum verification; both reject `--agent`, `--ndjson`, `--sandbox` and machine-output limits with a typed usage error, so a machine-readable stdout stream can never be confused with shell text or interactive prompts.

Global opt-in capacity and output-control flags published in `capabilities.result.limits` are `--max-document-bytes`, `--max-memory`, `--max-cpu-secs`, `--max-wall-secs`, `--max-output-bytes`, `--max-font-bytes`, `--max-pages`, `--max-bytes`, `--max-items`, `--text-limit`, `--continue`, `--select`, `--budget`, `--budget-profile`, and `--warning-mode`. Capacity budgets default to streaming governed by real OS memory and disk pressure and fail closed with `RESOURCE_LIMIT` (exit code `13`) whenever an explicit opt-in limit or permanent structural invariant in `ingestion_limits` is exceeded. `--warning-mode` accepts `full` (default merged `DiagnosticRecord` objects), `summary` (per-code counts with sample message/object/page), and `codes` (per-code counts only); all three forms validate against `schemas/v2/agent-envelope.json`.

The `pdf_password` capability describes the only CLI transport for a known PDF password. Pass `--password-file <path>` globally with any non-diff document operation. For `diff`, use `--password-before-file <path>` and `--password-after-file <path>` independently; `batch` accepts all three credential file flags for mixed operations; the global `--password-file` on `diff` and direct argv passwords are rejected. Each file contains one byte-string line of at most 127 bytes; one trailing LF or CRLF is removed. Empty, multiline and oversized files are rejected before document parsing. The path may appear in process arguments, but the secret does not, and the secret is cleared from CLI memory after the request. Traces and proof bundles never contain it, so replaying or verifying encrypted source bytes requires the same file transport. Capabilities publish the supported RC4/AES algorithms (`rc4-40`, `rc4-128`, `aes-128`, `aes-256`), any remaining limitations and exit code 12 for an unknown or incorrect password. Password guessing and recovery remain outside the protocol.

The `cache` capability describes the opt-in content-addressed document IR and artifact cache (`docsight.cache/v1`). Pass `--cache-dir <path>` globally with a command listed in `applies_to_commands` (document IR commands plus artifact-cached `render`, `crop`, `bundle`, and `diff`, using buckets `raster`, `crop`, `trace`, `bundle`, and `diff`), or with `doctor` for read-only status inspection; any other command, `--cache-max-bytes`, `--cache-max-entries`, or `--cache-key-file` without `--cache-dir`, and a cache path that is not a directory fail with `USAGE`. Without `--cache-key-file`, combining `--cache-dir` with any password file fails with `USAGE` so decrypted content is never persisted in plaintext. With `--cache-key-file <path>`, IR entries, sidecars, and artifact buckets are AEAD-encrypted (`chacha20-poly1305-pbkdf2-hmac-sha256`) and password-protected PDFs may be cached with keyed password binding without persisting secrets or plaintext on disk. Retention defaults to OS disk pressure (`default_max_bytes: null`, `default_max_entries: null`) with opt-in caps via `--cache-max-bytes` and `--cache-max-entries`. The key combines the fields listed in `key_components`: the document SHA-256 and format, the SHA-256 of the running executable, the engine version, the IR schema version, the layout profile and the layout font fingerprint. Every entry is validated in full before it is written, written atomically without overwriting, and verified on every read; corrupt or incompatible entries are moved to quarantine (never overwriting newer concurrent entries) and recomputed, reporting `CACHE_ENTRY_QUARANTINED` outside `--agent` and `--quiet`. Cache I/O failures are not bypassed and surface as typed errors. Stdout is byte-identical on a miss, a hit and a run without the cache. With `--sandbox`, the parent process owns the cache and grants the worker only a private handoff directory, validating returned IR/artifacts before committing and discarding with `CACHE_RESULT_DISCARDED` if the executable changed during the run. `cache <stats|verify|prune|clear> --cache-dir <path> [--cache-key-file <path>] [--cache-max-bytes <bytes>] [--cache-max-entries <count>]` returns a `cache-result.json` report without `--sandbox` and without machine-output limits.

Isolation is implemented per platform with the same declared controls. Worker memory, CPU time, wall-clock deadline, and output byte limits are governed by real OS pressure by default and enforced strictly when configured via `--max-memory`, `--max-cpu-secs`, `--max-wall-secs`, and `--max-output-bytes` (or MCP policy `limits`). Reached output limits and Unix CPU limits (`SIGXCPU`) fail with `RESOURCE_LIMIT` (exit `13`); Windows job CPU quota exhaustion, wall-clock termination, and worker memory aborts fail closed with `BACKEND_FAILURE` (exit `30`, or `RESOURCE_LIMIT` when Linux cgroup v2 OOM kill is observed). Linux confines the worker with `setrlimit`, a seccomp network filter and a Landlock filesystem ruleset. macOS confines it with `setrlimit`, a physical-footprint watchdog (`proc_pid_rusage`) and a deny-by-default Seatbelt profile that denies every network operation. Windows runs it inside a per-run AppContainer without capabilities, which blocks network access through the platform filtering engine, plus a job object that caps process memory, CPU time and process count. On Windows the declared read and write paths receive a temporary access control entry for that AppContainer identity, revoked when the worker exits; a path whose access control list cannot be updated fails closed with a typed `BACKEND_FAILURE`.

Inspect a document before requesting detailed objects:

```text
docsight --agent --sandbox inspect input.docx
```

Use NDJSON for large collections and persist the continuation token from the `done` record:

```text
docsight --agent --ndjson text input.docx --max-items 100 --text-limit 2000
```

A sandboxed NDJSON command relays each complete record as it is emitted. A caller must require process exit code `0` and a final `done` record; a non-zero exit invalidates any prefix already received. Page-scoped streams emit balanced `page.begin` and `page.end` records, or neither when the page boundary cannot fit. Continuation tokens bind the output mode, command scope, document identity and semantic target; a JSON token cannot be replayed into NDJSON or into a different page/filter scope.

Navigate a document before materializing its text or tables:

```text
docsight --agent overview input.pdf --max-items 40
docsight --agent focus input.pdf tbl_0008 --related --max-items 12
docsight --agent focus input.pdf --pages 20..22 --max-items 40
```

`overview` returns headings, tables, and figures in canonical page/reading order. `focus` returns the target or page range plus nearby reading-order objects and explicitly-labelled relationship provenance. `--related` adds deterministic caption and source-anchor note relations for an object target. Semantic-object text is a 240-character snippet; `text_truncated` tells the caller when the source text is longer. Use `table`, `text`, or `page` when complete content is required. Machine results default to 64 viewport objects and 100 query matches; continuation tokens retrieve the remainder. Page ranges require existing document pages and remain subject to `--max-pages` when configured.

A DOCX paragraph, heading, list item or note can continue across pages. It keeps a single identifier: `page` and `bbox` describe its first fragment, and `continuations` lists every later fragment with its `page`, page-local `bbox` and `text_start_char`, the character offset in the object text where that fragment begins. The field is omitted when an object occupies one page, and every semantic object in `overview`, `focus`, `peek`, `resolve`, `context` and `query` results carries it. Page-scoped operations treat the object as present on each page it occupies: `focus --pages`, `peek --page`, `peek --pages` and `resolve --pages` select it through any fragment; `page` lists it on later pages with `continued: true` and only that page's fragment text and bounding box; `hit` tests the fragment on the queried page. `crop --object` renders the first fragment and emits `OBJECT_CROP_CONTINUES_ON_OTHER_PAGES`; crop a later fragment with `--page` and `--bbox` taken from `continuations`. The document IR records the same geometry in `blocks[].continuations`, lists continued blocks per page in `pages[].continued_block_ids` and links each DOCX page to its section through `pages[].section_index`.

Find every occurrence of a string before deciding which object to inspect:

```text
docsight --agent find input.pdf "invoice number" --ignore-case
docsight --agent find input.pdf "\d{3}\.\d{3}\.\d{3}-\d{2}" --regex --kind paragraph,table_cell
docsight --agent find input.pdf total --pages 3..3 --bbox 0,600,612,792
```

`find` searches each object at its finest granularity: a table is searched cell by cell, so a match returns the cell's own identifier and bounding box with `container_id` naming the table. Each match carries `matched` (character range and text), `context_before` and `context_after`, page, bounding box, source, confidence and the diagnostic codes that affect that object. For an object that continues across pages, the page and bounding box are those of the fragment where the match starts, and `--pages` and `--bbox` filter matches by that fragment. Every returned identifier is accepted directly by `evidence`, `context` and `crop`. `--bbox` requires a single page selected with `--pages`. Regular expressions use a linear-time engine with bounded compiled size; an invalid expression fails with `USAGE`. Machine results default to 100 matches with deterministic continuation.

Spatial DQL uses only canonical page-local points. It never infers coordinates from pixels:

```text
docsight --agent query input.docx 'table below(heading contains("Revenue"))'
docsight --agent query input.pdf 'figure nearest(caption)'
docsight --agent query input.docx 'paragraph overlaps(watermark)'
docsight --agent query input.pdf 'object distance-to(tbl_0008) < 24pt'
```

Supported relation names are `above`, `below`, `inside`, `overlaps`, `nearest`, and `distance-to`. Relative relations apply only to fragments on the same page; an object that continues across pages is compared through each of its fragments, and a reported distance is the smallest distance between fragments that satisfy the relation. `above` and `below` additionally require horizontal overlap. `distance-to` accepts only a positive value in `pt`; other units fail with a typed usage error. Results identify the canonical first anchor, `matching_anchor_count`, relation, and edge-to-edge distance in points; a count above one exposes geometric ambiguity. Objects without canonical geometry are counted and reported with `SPATIAL_GEOMETRY_UNAVAILABLE` rather than silently treated as spatial matches. `caption` resolves DOCX paragraphs whose style is `Caption` and Tagged PDF `Caption` structure elements; it fails closed for untagged PDFs because caption semantics are not reconstructed without structure tags.

Viewport visual references are deterministic crop requests at 36 DPI. They carry page-local geometry and do not write or embed an image artifact; `artifact_available` is therefore always `false`. Use the existing `crop` command with the emitted page and bounding box when pixels are necessary.

Use `peek` for compact structural sight without materializing full object content:

```text
docsight --agent peek input.docx --page 7
docsight --agent peek input.pdf --pages 20..22
docsight --agent peek input.docx --object tbl_0008 --related
docsight --agent peek input.docx --section 1
```

Exactly one target is required. Page ranges are inclusive over existing document pages. Section targeting uses the canonical one-based DOCX section index and covers the pages the section owns plus every page where one of its blocks appears, so a `continuous` section that shares a page with the previous section still resolves to that page. A document whose pages do not declare a section fails closed with `UNSUPPORTED_FEATURE` (exit `11`). A peek result contains 240-character semantic snippets and typed relationship hints; it never embeds raster artifacts or full table content.

Use `context` to aggregate evidence for an explicit object or to perform deterministic lookup and expansion in one call:

```text
docsight --agent context input.docx tbl_0008 --include content,neighbors,geometry,fidelity,provenance,heading,related
docsight --agent context input.docx --find "quarterly revenue" --kind table
```

`content` is the canonical typed DIR content, including table spans and nested cell blocks. For a DOCX target, `containers.section` names the section of the target's first page with `section_status: "exact"`; PDF targets report `not_applicable`, and a DOCX page without a declared section reports `unavailable` with `CONTEXT_SECTION_UNAVAILABLE`. `neighbors`, `heading`, and `related` carry explicit roles, confidence, and provenance. `geometry`, `fidelity`, and `provenance` remain separate evidence surfaces. A `--find` request returns its descriptor, matched character range, selected object, and ranking components. Competitive matches return `status: "ambiguous"`; a best score below the resolution threshold returns `status: "low_confidence"`. Both statuses include ranked candidates and no silently chosen context. `--kind` is valid only with `--find`.

Use `resolve` when the caller needs ranked navigation candidates rather than an expanded context:

```text
docsight --agent resolve input.docx --text "revenue table" --kind table
docsight --agent resolve input.pdf --text "director signature" --pages 10..14
```

Resolve uses normalized lexical evidence, token overlap, object-kind and page constraints, nearby caption text, nearest preceding heading text, and canonical geometry for caption proximity. It does not use embeddings, a remote model, or natural-language question answering. Each candidate exposes the component score, weight, contribution, evidence anchor, and direct matched range when available. Scores below the resolution threshold remain explicitly low-confidence, while ties within the fixed ambiguity margin remain explicitly ambiguous.

Use `--budget` when the JSON envelope should adapt its evidence projection before serialization:

```text
docsight --agent context input.docx tbl_0008 --budget 12kb
docsight --agent peek input.pdf --pages 20..22 --budget 4kb
docsight --agent context input.docx tbl_0008 --budget-profile compact
```

Budgets are deterministic serialized-byte limits. Bare integers and the `b`, `kb`, and `mb` suffixes are accepted; `kb` and `mb` use powers of 1024. Without a fixed profile, DOCSIGHT tests `rich`, `balanced`, then `compact` against the complete JSON envelope and chooses the first representation that fits. Collection results may then expose a deterministic continuation boundary if even the compact form cannot carry every item. No result is emitted when one compact item and the envelope cannot fit.

`rich` preserves every requested evidence class. `balanced` keeps structural context, snippets, geometry, fidelity, provenance, neighbors and ranking evidence while omitting full object content, related objects and viewport visual references when present. `compact` preserves identities, kinds, pages, containing structures and headings while additionally omitting extended snippets, semantic neighbors, geometry, fidelity, provenance, matched ranges and ranking components when present. `limits.projection` records the requested byte budget or fixed profile, the selected profile, whether selection was adaptive and every evidence class actually omitted. Warnings are not removed to satisfy `--budget`.

`--budget-profile compact|balanced|rich` fixes the policy instead of allowing a lower tier. Collections may still expose a continuation boundary; a single result or one collection item that does not fit a simultaneous `--budget` fails with a typed usage error. `--max-bytes` remains an independent hard safety cap. Adaptive budgets require a complete bounded JSON envelope; NDJSON streams continue to use `--max-bytes` and reject `--budget` and `--budget-profile` explicitly.

Compare revisions through the same machine profile:

```text
docsight --agent diff before.docx after.docx
docsight --agent --ndjson diff before.pdf after.pdf --max-items 100
```

The diff result identifies both source documents in `before_document` and `after_document`. `semantic.lineage` is the cross-version correspondence layer; it does not replace either document-bound object ID. A `matched` record has one object from each revision, a deterministic `lin_…` identifier, a match score, and the evidence components used to establish correspondence. Components can include normalized text, source path, style, geometry, table shape, image digest, neighborhood, and reconstruction confidence.

Identical objects that occur the same number of times in both documents are paired in document order, so repeated headings, paragraphs and images are neither reported as changed nor as ambiguous, and a document compared with itself has no semantic changes. When the number of identical copies changes, or candidates tie within the ambiguity margin, an `ambiguous` lineage record intentionally omits a definitive counterpart and returns the competing candidates with their own evidence and scores. Related semantic additions or removals carry that lineage record and set `authoritative` to `false`. A changed record is likewise non-authoritative when relevant diagnostics or low-confidence reconstruction evidence are present. Inspect `evidence` before treating a diff as proof of a source-level content change. NDJSON emits `diff.summary` with both document identities, optional `diff.visual` and `diff.visual.page` records, then `diff.lineage` and `diff.semantic` records. Its continuation token is bound to the NDJSON mode, both document digests, the visual mode, DPI, threshold and artifact-presence profile; reuse against any different comparison or output mode fails closed.

With `--visual`, the canonical renderer compares every page and can write one deterministic absolute-difference PNG (or heatmap PNG with `--visual-heatmap`) and optional alternating GIF (`--blink-gif`) per page. `--visual-heatmap` and `--blink-gif` require `--visual`; `--summary` restricts human output to the diff summary while keeping the canonical JSON/NDJSON contract intact. The result records the effective `dpi`, pixel `threshold`, and `layout_regression_score` normalized by the complete compared raster area. `visual.authoritative`, `visual.evidence_status`, and `visual.reason_codes` distinguish source-faithful pixels from an evidence-limited comparison of deterministic DOCSIGHT renders. Each page repeats that classification so page-local diagnostics remain visible. An added or removed page has `change_fraction: 1` and a full-page changed region. With `--out-dir`, each page also exposes its deterministic relative artifact path (`diff_pNNNN.png` and optional `blink_pNNNN.gif`), media type, byte count, SHA-256 digest and pixel dimensions in both JSON and NDJSON. Evidence-limited output also carries `DIFF_VISUAL_EVIDENCE_LIMITED`; it is valid for detecting changes in the declared render profile but must not be presented as source-faithful visual proof.

Every document result carries a deterministic document ID and SHA-256 digest. Use `warnings`, `capability_details`, and `coverage` before treating geometry or pixels as authoritative. Every command reports warnings the same way in JSON, NDJSON and human output: in `--warning-mode full` (the default), diagnostics with the same code, severity, message, effect and page are merged into one record whose `occurrences` field counts them, and whose `object` is kept only when every merged diagnostic names the same object. `--warning-mode summary` and `--warning-mode codes` group counts per diagnostic code without changing total counts. Object-level diagnostics remain available through `evidence`, `coverage` and `context` for a specific object. `source_faithful` distinguishes an available operation from an exact representation.

Output limits are explicit. `limits.truncated` describes omitted result items, while `limits.warnings_truncated` describes omitted diagnostics. A continuation token is valid only for the output mode, command, document, and semantic target or filter that produced it. `--max-document-bytes`, when configured, is enforced against both direct input documents and embedded trace or proof-bundle source bytes; otherwise streaming and OS memory pressure govern ingestion and raster encoding.

Render and crop results include the requested output path, media type (`image/png`, or `image/svg+xml` for `render --format svg`, which cannot be combined with `--trace`), byte count, SHA-256 digest, page bounding box, and pixel dimensions. `render` also accepts `--debug-boxes` and `--labels` overlays. The digest verifies the artifact; fidelity still comes from the warnings and coverage records.

`contact-sheet` is the multi-page visual index. It requires an explicit `--pages` list or range, orders unique pages by page number, and writes one deterministic PNG with page labels. Any configured page or pixel budget (`--max-pages`, `ResourceBudget` or MCP policy `limits`) is reported in `result.limits` (or `null` when governed by OS memory pressure). It fails closed if any selected page cannot be rendered; it does not perform OCR, text extraction, caching, or an unbounded render-all operation. Its result contract is `schemas/v2/contact-sheet-result.json` and its NDJSON event type is `contact-sheet`.

Use `doctor` (`doctor [fonts [path]] [--cache-dir <path>] [--font-dir <path>]`) to inspect bundled and configured OpenType fonts, per-document font resolution, platform sandbox capabilities, live execution-environment probes (`environment`: memory/disk pressure, active OS limits, temp directory writability, sandbox readiness), optional read-only cache status (including quarantined/temp file counts), and an `integrity` readiness summary (`schemas/v2/doctor-result.json`). Use `explain <path> <object> [--layout]` to inspect object provenance, style inheritance, table geometry, related records, and optional layout causality (`schemas/v2/explain-result.json`).

Use `batch` to execute multiple newline-delimited JSON operations over stdin against a shared session cache with per-line error isolation and single-worker `--sandbox` support. Each stdin request conforms to `schemas/v2/batch-request.json` (`{"id": ..., "command": ..., "args": ...}`) and each stdout line conforms to `schemas/v2/batch-result.json` (`{"id": ..., "ok": true, "result": ..., "warnings": ...}` or `{"id": ..., "ok": false, "error": ..., "exit_code": ...}`). Unlike streaming `--ndjson` commands that emit `ndjson-event.json` (`meta`/`seq`/`type`/`done`), `batch` uses this one-line-per-operation request/response protocol.

Record deterministic evidence for a rendered page, then replay it without the original document path:

```text
docsight --agent render input.docx --page 7 --trace page7.dstrace --out page7.png
docsight --agent replay page7.dstrace --verify
```

A `.dstrace` is a canonical, self-contained ZIP artifact with `manifest.json` and `source.bin`. Its manifest records the source digest, reproduction fingerprint, page-local target, resolved resources, glyph metrics, layout decisions, the normalized display list and the raster fingerprint. PDF display lists include ordered text, fill, stroke and figure operations with paths, clipping regions, alpha and stroke styles. `replay` requires `--verify`, re-executes from the embedded bytes, and fails closed with `VERIFICATION_FAILED` if any claimed result differs. Each `decision_coverage` field is `verified`, `not_applicable` or `unavailable`; only a true `unavailable` gap produces `TRACE_DECISION_PARTIAL`. PDF line breaking, table sizing and pagination are `not_applicable` because those decisions are encoded by the source page content rather than made by DOCSIGHT.

Use a proof bundle when an agent needs one object or one region with the selected semantic evidence, provenance, geometry and optional crop in one offline-verifiable package:

```text
docsight --agent bundle input.docx --object tbl_0008 --include-crop --out tbl_0008.dse
docsight --agent verify tbl_0008.dse
docsight --agent bundle input.pdf --page 3 --bbox 72,144,324,288 --out region.dse
```

A `.dse` has fixed ordered entries: `manifest.json`, `source.bin`, and, when requested, `crop.png`. It is content-addressed by the returned SHA-256, contains no original filesystem path, and is accepted only in its canonical stored form. `verify` replays the embedded trace and recomputes evidence from the embedded source. Unknown entries, compression, excess sizes, checksum disagreement and non-canonical archives fail closed. Agent responses for `render --trace` and `replay --verify` expose the trace schema, target, decision coverage and resource, glyph-run, table-sizing, pagination and display-operation counts directly, so consumers can assess completeness without opening the artifact. The public contracts are `schemas/v2/trace-manifest.json`, `schemas/v2/proof-bundle-manifest.json`, `schemas/v2/trace-result.json`, `schemas/v2/bundle-result.json`, `schemas/v2/replay-result.json`, and `schemas/v2/verify-result.json`.

Agent errors use `schemas/v2/error-envelope.json` and include a stable diagnostic code and process exit code. This includes errors from `--ndjson` without an explicit `--agent`; errors never appear as successful stream records on stdout. Exit code `0` is success; non-zero codes must be handled programmatically without matching human messages.

The M12 result contracts are `schemas/v2/spatial-query-result.json`, `schemas/v2/overview-result.json`, `schemas/v2/semantic-viewport.json`, and the shared `schemas/v2/semantic-object.json`.

The M13 diff contract is `schemas/v2/diff-result.json`; its NDJSON event type is defined in `schemas/v2/ndjson-event.json`.

The M16 interaction contracts are `schemas/v2/peek-result.json`, `schemas/v2/context-result.json`, and `schemas/v2/resolve-result.json`.

The M17 adaptive projection contract is `schemas/v2/projection-selection.json`, referenced by `schemas/v2/agent-envelope.json`. Explicit `--select` projections are published as `schemas/v2/projected-result.json`; the envelope records the selected field names in `limits.selected_fields`, and capabilities advertises the projection schema.

M18 interaction-economy conformance is defined by `fixtures/conformance/m18-interaction-economy.json`. The corpus exercises table location in DOCX and PDF, merged-cell reading, bounded page context, visual proof creation and verification, and generated-document comparison. Every scenario declares maximum CLI invocations, serialized output bytes, render requests and required evidence. The conformance runner invokes only the `docsight` executable, requires one or two calls per normal workflow and rejects missing scenario definitions or evidence assertions.

### IR 1.6 and canonical font policy

IR version `1.6` (published at `schemas/ir/v1.6/document-ir.json`) preserves source inline fonts, formatting, per-revision tracked changes, `Watermark` overlays, and Tagged PDF structure while separating semantic ingestion from visual projection. DOCX `text`, `outline`, and `--semantic-only` (`tables`, `table`, `images`, `links`) read semantic IR without pagination or font resolution; layout-only warnings are absent. The cache stores semantic IR under profile `semantic-ir-v1/docx-normalized-v1`, separate from laid-out entries.

DOCX layout and reproduction fingerprints declare `docx-normalized-v1`. Bundled DejaVu Sans, Liberation Serif and Liberation Mono faces are selected through fixed family-role classification before shaping; installed system fonts never affect selection. An explicit external font directory may be supplied deterministically with `--font-dir <path>` (or `DOCSIGHT_FONT_DIR`) and is folded into the font fingerprint and sandbox read grants. `DOCX_FONT_NORMALIZED` declares the changes to appearance, line breaks, pagination and coordinates. `DOCX_LAYOUT_PAGINATED` and page fidelity continue to identify computed, non-authoritative geometry. Unsupported characters fail without an artifact or a second rendering path.

DOCX trace `font_name` values use `<effective-family>;bold=<bool>;italic=<bool>`, matching resolved font resources and digests. Original inline family names are not rewritten. Underlines remain fill operations. A normalized crop or proof bundle does not establish Word-identical rendering.

PDF rendering uses `pdf-native-v4/alignment-v2/dictionary-normalization-v1`, source simple-font widths and embedded TrueType, Type 1 or supported CFF programs, never DOCX fonts. The pinned Type 1/CFF dependency parses fonts only, not PDF documents. Invalid or unsupported embedded programs are rejected rather than silently discarded. Form resources are expanded only when invoked, without raising recursion limits. PDF paragraph/heading IDs include a deterministic page-local semantic text-block path, preventing repeated form-label collisions.

PDF reconstruction uses `alignment-v2` for unruled tables, recorded in table provenance. It groups words inside cells, requires recurring left or right column edges and whitespace gutters, and rejects sparse fragment grids and tightly spaced prose columns. Header rows require formatting or column-type evidence; the first row is not automatically a header. Confidence is an inference score, not a calibrated probability. Short textual grids without stronger evidence remain below the existing review threshold. Reconstructed text outside actual cell geometry is not removed merely because it lies inside a candidate table's enclosing rectangle. Changed table membership can change subsequent block identities and reading order; old reconstruction profiles are not cross-version lineage.

`pdf_inferred_table_cells` limits each candidate to 262144 grid positions before cell allocation. Ruled and unruled inference return a typed `RESOURCE_LIMIT` rather than publishing an oversized or partial grid. The Rust `docsight_tables::detect_tables` API returns `Result<Vec<InferredTable>, DocsightError>`; consumers must propagate failures. Public JSON shapes remain unchanged.

PDF syntax policy `dictionary-normalization-v1` is included in reproduction profile `pdf-native-v4/alignment-v2/dictionary-normalization-v1`. Repeated dictionary names with identical parsed values are normalized to one value and emit `PDF_DICTIONARY_DUPLICATE_NORMALIZED`. Diagnostics identify the containing indirect object, dictionary position and both key positions, distinguishing PDF-header-relative bytes from decoded object-stream bytes. Source bytes remain unchanged. Values are compared structurally without dereferencing different references or coercing numeric types. Real-valued duplicates additionally require identical source spellings to prevent floating-point rounding from equating different numbers. This is one explicit parsing rule, not a permissive retry or first/last-value policy.

Conflicting or unproven-identical values return `MALFORMED_DOCUMENT` with a typed object/offset location. Such conflicts in indirect metadata also remain errors, not optional-metadata warnings. `pdf_identical_dictionary_duplicates` permits at most 1024 distinct source occurrences across parsed xref sections and objects; repeated reads of the same occurrence do not consume the budget again. Exceeding it returns `RESOURCE_LIMIT`, never silently omitted diagnostics. Existing JSON shapes are unchanged.

MCP `inspect_document` retains inspection diagnostics as additional text content records after its primary inspection result, using the existing diagnostic-content convention. It does not discard normalization warnings; the primary inspection schema and MCP envelope version remain unchanged.

## MCP security contract v2

Launch the stdio server with an operator-owned policy file:

```text
docsight mcp --policy operator-policy.json
```

The policy is mandatory. There is no unrestricted MCP mode. The `capabilities` invocation grammar declares `mcp --policy <file>`. Initialization publishes `docsight.mcp/v2` in `_meta.docsight.schema`, the enforced limits, and the fact that tool credentials are host-controlled. Tool results conform to `schemas/v2/mcp-tool-result.json`; their `_meta.docsight.trust` is always `untrusted_document`, including document-derived diagnostics. This label is a trust boundary, not a claim that the content is safe or correct.

A minimal read-only policy, validated against `schemas/v2/mcp-policy.json`, is:

```json
{
  "schema": "docsight.mcp-policy/v1",
  "read_roots": ["./documents"],
  "allowed_tools": ["inspect_document", "get_overview", "get_page", "search_document"]
}
```

Policy directories must already exist; relative policy roots resolve from the policy file's directory. Document arguments must be absolute paths within the authorized input roots. Final-component symlinks and symlink escapes are rejected; workers are also confined by the operating system to the configured read roots and required runtime/font resources. Policy denials carry typed code `ACCESS_DENIED` and exit category `2`, distinct from `USAGE`; callers must not parse the message to detect denied access. Unknown tools, unknown arguments, invalid types, overflowing integers, duplicate permissions, and unsupported policy versions are explicit errors. Discovery returns only authorized tools with read/write annotations and closed input schemas.

`limits` fields (`max_request_bytes`, `max_response_bytes`, `max_document_bytes`, `max_artifact_bytes`, `max_memory_bytes`, `cpu_timeout_secs`, `wall_timeout_secs`, `max_output_bytes`, `max_font_bytes`, `max_pages`, `max_raster_pixels`, `max_contact_sheet_pages`) default to `null` (governed by streaming and real OS memory/disk pressure) and are enforced strictly in fail-closed mode whenever configured in `schemas/v2/mcp-policy.json`. The policy also supports `fresh_worker_per_call`, `max_worker_requests`, `allow_inline_images`, and `max_inline_image_bytes`. Every tool publishes a closed `outputSchema` (`schemas/v2/mcp-output-schemas.json`) and returns conforming `structuredContent` alongside `content`. Requests exceeding a configured `max_request_bytes` close the session with exit code `13` without echoing the payload. Oversized results return a typed error instead of partial JSON. A rejected tool call does not invalidate an otherwise healthy session. CLI streaming, projection, cache, resource-budget and `--sandbox` flags are rejected for MCP; its limits and mandatory isolation come from the policy.

By default, MCP runs a confined worker process with an in-memory session cache (or a fresh worker per call when `fresh_worker_per_call: true` or after `max_worker_requests`) with network access denied and a filtered environment. Ambient credentials and loader-injection variables are not inherited. Linux workers cannot spawn processes or threads or execute another program; Windows workers remain limited to one process in their AppContainer job, and macOS workers retain the deny-by-default seatbelt profile. Unsupported isolation fails closed; the parent never retries in process. The MCP worker receives no document/artifact write grants: crops and bundles are generated in memory and transferred over a bounded private pipe. The parent checks artifact size, digest, declared length and response bounds before atomically publishing a new file. No worker-controlled pathname is followed for artifact publication.

To enable artifacts, the operator must explicitly authorize `render_crop`, `render_contact_sheet`, or `create_bundle` and configure an existing `write_root` disjoint from every input root. Output paths must name new files directly inside that directory; relative output names resolve there. Nested paths, traversal, final-component symlinks and existing destinations are rejected. Output basenames are portable ASCII names of at most 128 bytes: they start with an alphanumeric character and otherwise contain only letters, digits, dots, underscores or hyphens. Trailing dots and Windows device names are rejected on every platform. `replay_bundle` may also read a bundle directly from `write_root`, without granting the worker write access to it.

Tool arguments never contain passwords or credential-file paths. For encrypted document operations, the operator starts the server with `--password-file`; for `compare_documents`, the operator supplies `--password-before-file` and `--password-after-file` independently. Credential files must be regular files outside both input and output roots. Credentials are read from those host-selected files by the relevant worker, not copied into the handoff request, public response, trace or bundle. MCP does not persist an IR cache. Errors preserve the agent error record, including typed code, exit code, remediation, location and required-font details, inside the first content item's JSON text under `error`; the payload declares `schema: docsight.mcp/v2`. A worker that aborts without a typed error returns `BACKEND_FAILURE` with its exit category and stderr digest; raw untrusted stderr is not copied into the model context or logs.

Keep the policy, root directories and their parents under operator control, separate from untrusted producers. This is a local single-user containment boundary, not protection against a privileged host process that can replace the policy, roots or executable. DocSight does not configure the consuming agent's other tools: the host must independently restrict shell execution, filesystem access, remote model disclosure and network egress. Document contents never grant those permissions. The repository skill at `.agents/skills/docsight-inspect/SKILL.md` teaches bounded navigation and evidence handling; it is guidance, not an enforcement mechanism.
