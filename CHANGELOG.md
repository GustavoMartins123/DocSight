# Changelog

## 0.1.1 - 2026-12-29

### Added

- Additional MCP tools for spatial queries, object and layout explanations, coordinate hit-testing, coverage inspection, contact sheets, and environment diagnostics.
- Full command parity for batch execution across direct and sandbox modes.
- Live execution-environment probes and integrity summaries in `doctor`.
- Full PDF AES-256 (V5/R5 and R6) decryption support.
- Support for PDF function-based shading (Type 1) and shading patterns (Pattern Type 2).
- Support for 1-, 2-, 4-, and 16-bit and Adam7 interlaced PNG decoding.
- Expanded DOCX numbering with style-linked numbering, legal decimal inheritance, suppression overrides, and additional number formats, style-cascaded table row policies and overrides (repeating headers, split prevention, and exact row heights, with extended clipping for runs and shapes), and DrawingML basic shapes and textboxes (including floating anchors) with fill, stroke, and text-box geometry.
- Deterministic filtered scaling for embedded raster figures during rendering.
- Required GitHub build provenance attestations for release archives.
- Graduated text, pixel, and streaming multipage quality metrics for document evaluation.

### Changed

- Replaced third-party glyph rasterization with an on-demand analytical outline rasterizer and lazy bundled font loading to reduce startup time and memory usage.
- Improved performance and reduced allocations across PDF parsing, vector rasterization, coverage indexing, semantic diffing, and single-pass streaming sandbox cache handoffs, removing hardcoded glyph cache caps.
- Improved semantic diff structural lineage precision using heading path, section, and table context.
- Aligned agent capabilities, v2 protocol schemas, and product documentation with the current command and DOCX feature surface.

### Fixed

- Fixed a concurrent cache overwrite race in font shaping and glyph bitmap caching.
- Guarded decoded PDF image allocations against configured resource budgets and available host memory.
- Fixed macOS sandbox path traversal across root symlinks, process memory measurement, and process-group cleanup.
- Fixed sandbox path grants for batch operations and capability and schema reporting mismatches.

## 0.1.0 - 2026-12-27

### Added

- Interactive CLI update prompt and built-in update command with verified downloads.
- Batch execution for running multiple operations in a single session.
- Environment diagnostics and layout explanations for DOCX documents.
- SVG page export and visual layout overlays.
- Expanded spatial search with boolean operators, regular expressions, table cell coordinates, hyperlinks, and captions.
- Highlighted changed regions in visual comparisons and semantic comparison for lists, shapes, notes, hyperlinks, comments, overlays, and tracked changes.
- Watermark detection for DOCX and PDF documents.
- Support for PDF transparency masks, blend modes, gradients, patterns, inline images, and color profiles.
- Support for PDF 2.0 files, tagged structure, rotated and cropped pages, hybrid scan detection, additional embedded font formats, and custom font directories.
- Support for DOCX multi-column layouts, floating images, headers and footers, footnotes and endnotes, comments, tracked changes, cross-references, bookmarks, right-to-left text, and large archives.
- Optional encrypted cache and caching for renders, crops, proofs, and comparisons.
- Inline cropped image responses and configurable warning output.
- Optional resource limits for memory, execution time, output size, pages, and image dimensions.

### Changed

- Consolidated distribution into a single executable.
- Reduced memory usage on large documents through streaming and on-demand loading instead of fixed limits.
- Updated the document schema and removed deprecated legacy schemas.
- Improved performance across font loading, rendering, table detection, search, comparison, and repeated sessions.

### Fixed

- Fixed missing diagnostics in tool responses and DOCX table cells.
- Fixed decryption for modern encrypted PDFs and tightened validation of malformed streams and images.
- Fixed color handling inside transparent PDF groups and malformed PDF structures.
- Strengthened archive validation against malformed packages, unsafe paths, and unsafe XML input.
- Hardened sandbox isolation and safe file output.

## 0.0.1 - 2026-12-15

- Add the bounded `contact-sheet` command for deterministic, labeled PNG indexes over explicitly selected DOCX or PDF pages, with page-count and pixel limits, fail-closed rendering and agent metadata.
- Make MCP password inspection use the canonical encrypted-PDF path, expose the same evidence record and diagnostics as the CLI, and select document or proof-bundle verification from the named tool instead of a filename extension.
- Use the trace reproduction fingerprint as the single canonical fingerprint implementation and make the `fingerprint` command report the same value; existing trace and proof-bundle fingerprints remain unchanged.
- Make a sandbox child with the child marker but no explicit policy fail closed with `BACKEND_FAILURE`, and make `docsight-tables` the sole public owner of table format exporters.
- Add five golden product workflows as executable task scenarios: inspect a DOCX from structure to fingerprint, compare two revisions with self-diff identity and render evidence, verify support and fidelity with coverage and evidence, investigate a PDF region from search to visual crop, and reproduce offline with proof bundles and verified traces.
- Add `WORKFLOWS.md`, a public guide that runs each journey with the CLI surface only, in human and `--agent` forms, with budgets, typed errors and determinism rules, bound to the manifests that the test suite executes.

- Add `benchmark hotspots`, a cross-platform native harness for large deterministic keep-with-next, canonical/coverage, PDF table/resource/vector/trace, semantic diff and Unicode search workloads. Repetitions must produce identical bounded evidence bytes; wall times are observational and are not portable budgets.
- Add `benchmark operations`, a per-operation client-to-process matrix with cold and warm runs over small DOCX/PDF fixtures, the specification document, paired and self diffs, page-one renders and a typed-error probe. Cold iterations must be byte-identical, warm output must equal cold output, render artifacts must keep their digest, and wall, stdout-byte and peak-memory ceilings in `benchmarks/ds18-operations.json` are enforced by `--check`, with wall ceilings skipped explicitly off the reference host.
- Record the first Windows x64 release baseline: every small-document operation completes in 30–110 ms with warm runs at or above cold runs, so startup dominates and the cache pays off only once parsing or layout dominates.
- Enforce the operation matrix in CI on the Windows target, where wall ceilings, determinism, exit codes and stdout byte counts all apply.
- Document the measured cost structure: about 26 ms of process startup per invocation, pixel-linear rasterization at about 40 ns per pixel dominating engine time on small pages, a 29-page cache win from 74 ms to 38 ms, and about 100 ms of Windows sandbox overhead per call, guiding clients toward fewer, larger invocations.

- Ship five versioned agent task scenarios in `fixtures/tasks/` that an external integrator can run with only the `docsight` executable: DOCX table audit with render proof, bounded text and table extraction, PDF search with context and evidence chaining, paired and self document comparison, and typed-error diagnosis of an unsupported document. Every scenario declares its invocation and byte budgets, chains object identifiers between steps without format-specific glue, verifies render digests, and reproduces byte-identical output on repeat.
- Add the `task_scenarios_cli` integration suite, which executes every shipped scenario end to end under `--sandbox`, enforces budgets, checks required evidence pointers and exact values, verifies artifact digests, rejects unknown commands and placeholders before any invocation, and fails on any nondeterminism beyond the caller-chosen scratch directory.
- Add `task run` to `cargo xtask`, which runs a `docsight.task-scenario/v1` manifest against any engine binary through the isolated runner with `--sandbox`, records engine and scenario digests, per-step exit codes, output digests and typed error codes in a `docsight.task-receipt/v1` receipt registered in `schemas/tooling/v2/evidence.json`, and exits nonzero when a budget, exit code, evidence pointer, artifact digest or error code differs. Task engines pass through the host `APPDATA` and `LOCALAPPDATA` values that the Windows isolated worker needs to spawn; without them the worker fails closed with `BACKEND_FAILURE`.

- Declare code signing and build provenance per target in `release/distribution-policy.json`: Authenticode for Windows, Developer ID with notarization for macOS and a GitHub artifact attestation for every archive. Each entry is required, pending a credential or not applicable, and a required entry pins its publisher.
- Add `release signature`, which classifies the signature embedded in both packaged executables from their Mach-O or PE structures and, where the policy requires one, verifies publisher, timestamp, hardened runtime and notarization with `codesign`, `spctl` or `Get-AuthenticodeSignature` on the native host.
- Add `release provenance`, which verifies an archive's attestation with `gh attestation verify` against the policy repository, release workflow, source commit and GitHub-hosted runners.
- Require signature receipts that describe the packaged executables and satisfy the policy when assembling a release candidate, and add the `authenticated-distribution` readiness criterion, which fails while signing or provenance is pending.
- Sign and notarize the macOS executables and attest candidate provenance in the release workflow only where the policy requires it, restrict elevated token permissions to the provenance job, and install every candidate on a fresh runner of each target following INSTALL.md without Rust.
- Add `release lifecycle`, which installs a previous release and a candidate side by side, compares their capabilities, rolls back with byte-identical results, removes the candidate and fails on undeclared breaking changes or on state written outside the installation.
- Pin every CI action to a full commit recorded in RELEASE.md and stop persisting the job token in checkouts.

Signing and notarization need maintainer certificates, and attestations need a public repository or GitHub Enterprise Cloud. Until then every signing entry stays pending, candidates remain unsigned and readiness reports it.

- Read the text of PDFs whose embedded font program cannot be parsed, such as OpenType fonts with CFF outlines, when a `ToUnicode` map or an explicit encoding decodes it, painting those glyphs with the fallback set and reporting `APPROXIMATED_PDF_FONT`. Text that depends on the unreadable program still fails closed.
- Report a malformed PDF document information dictionary as unknown metadata with `PDF_INFO_UNREADABLE` instead of rejecting a document whose text and structure are readable.
- Merge warnings that repeat the same code, severity, message, effect and page into one record with an `occurrences` count in JSON, NDJSON and human output, so a condition that affects many objects no longer floods the output. A two-column paper went from 899 warning records to 110.
- Pass the sandbox policy to the isolated worker so its CPU time and memory limits are the ones the caller configured rather than the defaults, enforce the 30-second CPU budget as CPU time on the worker process, and stop only a blocked worker at a separate 120-second wall-clock deadline, with a distinct message for each limit.
- Rasterize PDF strokes by testing each segment, join and cap only over the pixels it can reach instead of every pixel of the whole stroke. Output is byte-identical; a page whose table borders are long polylines rendered in about 0.04 s instead of 17 s.
- Accept a PDF whose `%PDF-` header follows only whitespace or NUL bytes within the first 1024 bytes, read its byte offsets relative to the header as PDF readers do, and report `PDF_HEADER_OFFSET`. Other leading bytes are still rejected.
- Read DOCX spacing, indentation, page size and margin lengths written as decimals within 0.001 of a whole number of twentieths of a point, such as `240.00000000000003`, as that whole number and report them once with `DOCX_MEASURE_ROUNDED`, instead of rejecting the document. Other non-integer lengths are still rejected.
- Pair identical headings, paragraphs and images that occur the same number of times in both documents in document order, so a document compared with itself reports no semantic changes and repeated content is no longer reported as removed and added. A change in the number of identical copies remains ambiguous.
- Accept PDF form XObjects whose resources list the form itself or an ancestor, including forms that inherit their parent's resources, and reject a form XObject cycle only when content actually invokes it.
- Classify every corpus case by document class and complexity using the versioned taxonomy in `release/document-classes.json`, and require the case format and expected outcome to agree with its class.
- Add `quality measure`, which measures each corpus document twice in the packaged engine and reports determinism, class signals, page-one raster coverage, empty self-diff and adversarial rejections, plus structure, text, geometry, diagnostics, render and diff agreement with ground truth, per document and per class, with the basis of every result and no extrapolation beyond the listed documents.
- Add `quality prepare` and `quality validate` for a ground truth register whose records stay `unreviewed` until a named reviewer binds a review note, and `quality compare` to list regressions between two measurements.
- Record the readiness thresholds as an engineering proposal and keep V1 readiness blocked until a reviewed policy approves them.
- Add adversarial corpus cases for broken PDF cross-reference tables, incomplete and truncated DOCX packages, invalid OOXML markup and XML nesting beyond the published depth limit.

- Add an opt-in content-addressed document IR cache with `--cache-dir`, `--cache-max-bytes` and `--cache-max-entries` for the eighteen commands that read the IR. Keys cover the document digest and format, the executable digest, engine and IR schema versions, layout profile and font fingerprint; output is byte-identical on a miss, a hit and without the cache.
- Write cache entries atomically without overwriting, validate every entry in full before reuse, quarantine invalid entries with a reason and parse the document again, evict least-recently-used entries at the byte and entry limits and remove stale temporary files.
- Keep the cache in the parent process under `--sandbox`: the worker receives only the key, a validated entry or a private result directory, and the parent validates the returned IR before storing it.
- Validate a document IR in full, including its canonical form, before writing it to the cache, verify integrity, key, document identity and IR version on every read, and verify the canonical form again for entries returned by a sandboxed worker and during `cache verify` and `cache prune`.
- Record whether a cache entry was produced in process or by a sandboxed worker and report both counts in `cache stats`.
- Quarantine an entry only while the file still holds the rejected bytes, so a concurrently published entry is never quarantined by mistake, and let the parent revalidate an entry its worker rejected instead of trusting the worker.
- Add a sandbox write-path probe and worker test, a `fuzz_cache_entry` fuzz target, and tests for interrupted processes and unwritable cache directories.
- Add the `cache stats|verify|prune|clear` command with the `cache-result.json` schema, the `cache` capability and the `CACHE_ENTRY_QUARANTINED` and `CACHE_RESULT_DISCARDED` diagnostics. `--cache-dir` is rejected with `--password-file` and for commands that do not read the IR.

- Lay out every DOCX section with its own page size, orientation, margins, start type, title page, page numbering and default, first-page and even-page headers and footers, and link each DOCX page to its section through `section_index`.
- Paginate DOCX paragraphs, headings, list items and notes by line with `keep-with-next`, `keep-lines` and widow/orphan control. A block that continues across pages keeps one identifier and exposes page-local `continuations`; `find`, `page`, `hit`, `focus`, `peek`, `resolve`, `context`, spatial queries and `crop` use the fragment on the relevant page.
- Resolve `PAGE`, `NUMPAGES` and `SECTIONPAGES` header and footer fields per page, including simple and complex fields, restarts and roman or letter formats.
- Advance the Document IR schema to 1.3 with additive section, page, layout flag and continuation fields, and add the optional `continuations` field to agent semantic objects and `continued` to page spans.
- Stop emitting `DOCX_SECTIONS_COLLAPSED`; emit `DOCX_PAGINATION_BLOCK_GRANULAR` only for a table that moves to the next page as a whole, and report the remaining section, header, footer and page-number limitations with dedicated diagnostics.
- Preserve DrawingML lines as `Shape` blocks with `DOCX_SHAPE_VISUAL_OMITTED` instead of rejecting the document.

- Replace all permanent interpreter tooling and auxiliary tests with native Rust modules and integration tests in xtask.
- Route release, notices, changelog, smoke, corpus, beta, validation and readiness through cargo xtask and guard the Rust-only architecture in CI.
- Require both docsight and docsight-worker in every native archive.
- Version native validation receipts as v2 with explicit pass, fail, unavailable, blocked and not_run states and nullable unavailable exit codes.

These changes implement the first public alpha; they do not claim a completed
native validation campaign, real beta, signed release or V1 acceptance.

- Gate five native targets on locked tests/builds, extracted-binary smoke checks and the synthetic corpus.
- Generate deterministic Git-range release notes and locked dependency license notices.
- Collect opt-in local beta metadata without document content, paths, passwords or automatic upload.
- Validate hash-pinned corpus cases, paired-document diffs, typed errors and repeated output bytes.
- Detect documents changed during the final corpus command, not only between repeats.
- Retain all validation gates and distinguish failed tests from unavailable compilers.
- Evaluate candidate-bound V1 evidence and preserve open engine gaps and required human reviews.
- Version maintainer evidence schemas separately from the public agent v2 contract.
- Reject JSON numeric overflow, relabeled crash reports, symlinked license resources and corrupt archive streams.
- Preserve Windows static CRT build flags and ship all IR schemas and referenced offline guides.
- Document installation, real beta consent, before-fix regressions and release review procedures.

- Add a pinned release benchmark runner and locked dependency enforcement.
- Add deterministic release packaging, target validation and SHA-256 verification.
- Add installation instructions and the workspace-declared dual license texts.
