# Backlog

Work that is known, deliberately deferred, and classified by whether it blocks the first serious release.

`PRODUCT_SCOPE.md` states what DocSight promises today. This file states what it does not promise yet and when that is expected to change. Nothing here is a commitment to a date; the classification is about ordering, not scheduling.

Classification:

- **v1** — required before DocSight can be installed and trusted by a third party. A gap that makes a common real document unusable, or that makes an existing promise unreliable.
- **post-v1** — real value, but the product is honest and useful without it.
- **experimental** — unproven direction. Needs a use case, a contract and a test strategy before any code.

---

## v1

### Operability

The 2026-09-23 architecture and real-use audit reopened five v1-blocking families tracked in `release/known-gaps.json`. Four (`artifact-output-safety`, `mcp-security-boundary`, `diff-ndjson-continuation`, and `agent-contract-alignment`) are now implemented, verified, and reconciled below. One family remains open:

| Item | Current state |
| --- | --- |
| DOCX visual fidelity | The canonical bundled-font normalized profile, shaping, antialiased rasterization, formatted runs/headers and paginated tables are implemented; normalized output is not Word parity, and reviewed real-document accuracy gates remain open. |

### Evidence that requires people

Tooling can prepare these, but only people can produce them. None exists yet.

| Item | Current state |
| --- | --- |
| Reviewed ground truth for each document class | `release/ground-truth` holds no records, so every class rests on engine consistency or on corpus expectations only. `quality prepare` proposes records; a reviewer must check and sign them off as described in RELEASE.md. |
| Consented real documents per class | The tracked corpus is synthetic. `docx-text`, `docx-multi-section`, `pdf-text` and `pdf-visual` have no documents at all. |
| Approval of the readiness thresholds | `release/readiness-policy.json` records the 100-document and 25-real-per-format thresholds as `engineering-proposal`; approving them takes a reviewed commit and an approved `policy` review. |

### Pending operation-benchmark measurements and guards

Recorded 2026-09-20. The operation matrix, budgets and cost structure in `benchmarks/ds18-operations.json` and `PERFORMANCE.md` were measured on Windows x64 release only.

| Item | Current state |
| --- | --- |
| Linux x86_64 operation numbers and peak-memory budgets | `max_peak_memory_bytes` is null everywhere and wall ceilings carry a Windows reference. Measuring on the canonical Linux host, filling the memory budgets and confirming the Windows ceilings still hold is pending maintainer action. |

---

## post-v1

- Mesh shading (`ShadingType 4`–`7`) painting. Function-based (`ShadingType 1`), axial (`ShadingType 2`), radial (`ShadingType 3`) and shading patterns (`PatternType 2`) are painted; unsupported mesh shadings remain unpainted and reported through `PDF_SHADING_UNSUPPORTED`.
- Complex DOCX DrawingML shapes and floating text reflow. Basic DrawingML shapes (`line`, `rect`, `roundRect`, `ellipse`) and `<wps:txbx>/<w:txbxContent>` textboxes are projected with canonical geometry, fill, stroke, raster/SVG and trace output; custom geometries, non-basic presets, rotations, gradients/effects (`DOCX_SHAPE_VISUAL_OMITTED`) and true text wrapping around floating anchors (`DOCX_FLOATING_WRAP_APPROXIMATED`) remain partial.
- Page parity with restarted numbering. An `evenPage` or `oddPage` section break decides parity by physical page number, while even-page headers and footers follow the displayed page number; the two can disagree when a section restarts its numbering.
- Unequal-width and balanced section columns in DOCX. Style-cascaded and direct table row policies (`w:tblHeader`, `w:cantSplit`, exact/minimum `w:trHeight`, `w:vAlign`, `val="0"` overrides) and multilevel numbering (`<w:pStyle>`, `<w:isLgl/>`, `numId="0"` suppression, and 16 OOXML `ST_NumberFormat` formats: `decimal`, `decimalZero`, `upperRoman`, `lowerRoman`, `upperLetter`, `lowerLetter`, `bullet`, `none`, `ordinal`, `cardinalText`, `ordinalText`, `hex`, `chicago`, `decimalEnclosedCircle`, `decimalEnclosedParen`, `decimalEnclosedFullstop`) are implemented.
- Untagged PDF caption reconstruction. Tagged PDF `Caption` structure elements are already resolved by the `caption` DQL selector; untagged PDFs still fail closed.
- Table detection quality: calibrated confidence for unruled and partially-ruled tables, and a second detector with declared provenance.
- Quality measurement of real documents from private registers across all five native targets, with per-class comparisons between release candidates.
- Distribution authentication: signing and macOS notarization, with maintainer credentials and clean-machine validation. Native package generation, checksums, installation instructions and a five-target validation workflow are implemented; their existence does not prove a release has been built or published.

---

## experimental

Nothing here is planned. Each item requires a written use case, a stable contract and a test strategy before implementation, per Rule 1 of the implementation plan.

- DQL beyond the current constrained selector grammar: joins, aggregation, user-defined predicates.
- A plugin interface for third-party detectors or exporters.
- Incremental or streaming ingestion of very large documents.
- A local viewer or TUI over the IR.
- Structured export targets beyond the current ones, such as a normalized archival format.

Items explicitly rejected rather than deferred are listed under *Out of scope* in `PRODUCT_SCOPE.md`.


## Reconciled implemented items

Incremental PDF cross-reference updates (`Prev` chains, formerly A1b) are already
implemented in `crates/docsight-pdf/src/syntax.rs`. The existing
`reads_cross_reference_streams_with_compressed_objects` integration test in
`crates/docsight-pdf/tests/pdf.rs` includes an `incremental_update: true` case.
This corrects the stale backlog classification; it is not a new parser
implementation or a claim that the native test was rerun in every environment.

Multi-section DOCX geometry and line-level pagination are implemented in
`crates/docsight-layout` on Document IR schema 1.3. Each section applies its own
page size, orientation, margins, start type, header and footer variants and page
numbering; paragraphs split by line across pages with keep-with-next,
keep-lines and widow/orphan control, and a paragraph that continues on later
pages keeps one identifier with page-local continuation geometry. The
behaviour is covered by `crates/docsight-layout/tests/pagination.rs`,
`crates/docsight-ooxml/tests/sections.rs` and the CLI contract tests. Both items
are recorded as resolved in `release/known-gaps.json`; the remaining layout
limitations are listed under post-v1 above with their diagnostics.

Release candidate tooling is described in RELEASE.md and beta observation tooling
in BETA.md. The machine-readable `release/known-gaps.json` retains every open V1
family above. A completed tooling implementation is not completion of the native
validation, real beta or V1 acceptance criteria.

Per-invocation overrides for ingestion limits (`--max-document-bytes`) are
implemented in `crates/docsight-cli` and `crates/docsight-core`. Callers can
override the default 64MB inspection limit per invocation (e.g.
`--max-document-bytes 128mb`), propagating through sandbox workers and cache
handoffs while enforcing `RESOURCE_LIMIT` (exit code 13) when exceeded.
Covered by `crates/docsight-cli/tests/m9_hardening_cli.rs`.

The line-ending guard for byte-asserted and tracked text files is implemented
in `xtask/src/architecture.rs`. The `cargo xtask rust-only` gate verifies that
no tracked text or schema files contain CRLF line endings, enforcing strict
LF endings across the repository.

Artifact output safety, MCP security boundary v2, diff NDJSON continuation and
agent contract alignment are implemented and verified across
`crates/docsight-cli/tests/artifact_safety_cli.rs`,
`crates/docsight-cli/tests/mcp_cli.rs`,
`crates/docsight-cli/tests/m8_diff_cli.rs`,
`crates/docsight-cli/tests/agent_protocol_cli.rs`,
`crates/docsight-cli/tests/contract_batch_cli.rs` and
`crates/docsight-cli/tests/m15_conformance_cli.rs`, and are recorded as
`resolved` in `release/known-gaps.json`.

PDF Image XObjects (`JBIG2Decode`, `CCITTFaxDecode`, `JPXDecode`, 1/2/4/8/16-bit
depths, `DeviceCMYK`, `Indexed`, `CalGray`, `CalRGB`, `Lab`, colour-key and soft
masks), PDF annotation appearance streams (`/AP /N`), DOCX/PDF `Watermark`
overlays, per-revision DOCX tracked changes, Tagged PDF `Caption` DQL selection,
non-IR content-addressed artifact caching (`raster`, `crop`, `trace`, `bundle`,
`diff`) and opt-in AEAD cache encryption (`--cache-key-file`) are implemented on
IR `1.6` and documented in `PRODUCT_SCOPE.md` and `AGENT_PROTOCOL.md`.

Full PDF AES-256 V5/R5-R6 interoperability (`/Perms` verification, `/CF`
`/StmF`/`/StrF`/`/EFF` crypt filters, `EncryptMetadata`, encrypted object
streams, per-object `/Crypt` overrides and RFC 4013 SASLprep UTF-8 password
normalization), PDF `ShadingType 1` (function-based 2D) and `PatternType 2`
(shading patterns in fill and stroke paths), full PNG 1/2/4/8/16-bit and Adam7
interlaced decoding with exact pre-scale `tRNS` matching, and deterministic
premultiplied filtered figure scaling (area-weighted box downscaling and
fixed-point/integer bilinear upscaling) are implemented and verified across
`docsight-core`, `docsight-pdf`, `docsight-render` and `docsight-cli`.

DOCX style-cascaded table row policies (`w:tblHeader` repeating headers without
orphaning or duplication, `w:cantSplit`, exact/minimum `w:trHeight`, `w:vAlign`,
and `val="0"` overrides), multilevel DOCX numbering (`<w:pStyle>` style links,
`<w:isLgl/>`, `numId="0"` suppression, and 16 OOXML `ST_NumberFormat` formats
with fail-closed `UnsupportedFeature` for others), DrawingML basic shapes
(`line`, `rect`, `roundRect`, `ellipse`) and textboxes (`<wps:txbx>/<w:txbxContent>`)
projected through IR, layout, raster, SVG and trace/replay, structural-context
lineage disambiguation in `docsight-diff` (enclosing heading chain, section index,
table headers, and distinct neighbor anchors while preserving fail-closed
`DIFF_LINEAGE_AMBIGUOUS` on true ties), and graduated quality metrics in `xtask`
(normalized text similarity, pixel-tolerance PNG comparison, and streaming
multi-page geometry and render observation/grading) are implemented and verified
across the workspace.
