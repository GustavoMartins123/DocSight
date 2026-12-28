# Product scope

DocSight is a local, headless, deterministic tool for inspecting, structuring, rendering, comparing and extracting evidence from DOCX and PDF documents.

This document answers one question: **what does DocSight promise today?**

It is normative. A command may not claim more than this document lists, and any behaviour listed under *Partial* must expose its limitation through a typed diagnostic rather than silently degrading. The command surface is declared programmatically by `docsight --agent capabilities`; the two are kept in sync by `crates/docsight-cli/tests/product_scope.rs`.

Everything runs offline. Parsing, layout, rendering, diffing and verification never require the network, Word, Excel, LibreOffice, COM automation or a remote service.

---

## Supported

Behaviour in this section is implemented, tested and source-faithful unless a document itself triggers a diagnostic.

### Input and identity

- DOCX (OOXML wordprocessing) and PDF, detected by magic bytes and never by file extension.
- Content-addressed document identity: `sha256` of the exact bytes, and a `doc_…` identifier derived from it.
- Deterministic object identifiers derived from the document digest plus a normalized semantic source path. The same bytes produce the same identifiers on every platform, regardless of file name or location.
- Permanent structural invariants (compression ratio, XML depth and token bytes, style and table nesting depths, layout stabilization passes, PostScript glyph outline points, dictionary duplicate normalization, progressive JPEG scans, cycle detection, path traversal guards, checked overflow and `MAX_PDF_PASSWORD_BYTES = 127`) are always enforced. Capacity limits (document size, archive entries and uncompressed bytes, font bytes and file count, pages, objects, raster pixels, contact sheet pages, find matches, worker memory/CPU/wall/output and cache bytes/entries) default to streaming governed by real OS memory/disk pressure (`null`), and are enforced strictly as fail-closed `RESOURCE_LIMIT` errors (exit `13`) whenever configured explicitly via `--max-*`, `--cache-max-*`, `ResourceBudget` or MCP policy `limits`. The active structural invariants are published as a machine-readable catalogue in `capabilities` under `ingestion_limits`.

### Document IR

- A single normalized `Document` IR shared by both formats, versioned by `schema_version` and `engine_version` and published as a JSON Schema at `schemas/ir/v1.6/document-ir.json`.
- Modelled entities: document, metadata, styles, sections, pages, blocks, table cells, overlays, resources, hyperlinks, comments, tracked-change counts and diagnostics.
- Block kinds: paragraph, heading, list item, table, figure, note, unknown.
- Canonical ordering is a contract, not a convention: pages ascend, blocks ascend by page and reading order, page indexes agree with block placement and every object identifier is unique. Ingestion validates this and fails closed with `BACKEND_FAILURE` if a producer breaks it.
- Fidelity is derived from the IR's own diagnostics by a single catalogue in `docsight-core`, so `inspect`, `coverage` and `evidence` cannot disagree about what a document lost.
- Every visible block carries, when knowable: identifier, kind, page, bounding box, z-index, reading order, source provenance and confidence.

### DOCX

- Paragraphs, headings, list items, structural tables, figures, DrawingML basic shapes (`line`, `rect`, `roundRect`, `ellipse` and `<wps:txbx>/<w:txbxContent>` textboxes), footnotes and endnotes.
- Source run fonts, sizes, bold, italic, underline and explicit colors, including paragraph/character style inheritance and document defaults. The `docx-normalized-v1` visual profile uses bundled DejaVu Sans, Liberation Serif and Liberation Mono; original font names remain in the IR. Shaping and rasterization share effective font bytes and resources carry their digests.
- Equal-width multi-column body flow and binding gutters. Contextual paragraph spacing, automatic/exact/minimum line height, hanging list markers and independent numbering sequences with start overrides, style-linked numbering (`<w:pStyle>`), `<w:isLgl/>` decimal inheritance, `<w:numId w:val="0"/>` suppression, and OOXML `ST_NumberFormat` labels (`decimal`, `decimalZero`, `upperRoman`, `lowerRoman`, `upperLetter`, `lowerLetter`, `bullet`, `none`, `ordinal`, `cardinalText`, `ordinalText`, `hex`, `chicago`, `decimalEnclosedCircle`, `decimalEnclosedParen`, `decimalEnclosedFullstop`; unsupported formats fail closed with `UnsupportedFeature`).
- Row-level table pagination, including style-cascaded and direct `w:tblHeader` repeating header rows, `w:cantSplit`, exact/minimum `w:trHeight`, `w:vAlign`, `val="0"` row-policy overrides, legal line cuts in oversized rows, per-cell page continuations, structural child geometry, nested content, source grid widths, margins, fills and single-line borders.
- Formatted header/footer paragraphs and tables reserve body space. Page-dependent fields are stabilized by bounded iterative pagination. Unsupported numbering formats and out-of-page headers/footers fail explicitly rather than changing their meaning.
- Table grid with row and column spans, nested tables, cell text and cell geometry.
- Style definitions with `basedOn` inheritance, including the default paragraph style and document defaults for `keepNext`, `keepLines`, `pageBreakBefore` and `widowControl`.
- Sections from every paragraph-level and final `sectPr`: page size and orientation, margins, header and footer distances, start type (`nextPage`, `continuous`, `evenPage`, `oddPage`, `nextColumn`), title page, page-number restart and format, and default, first-page and even-page headers and footers inherited from the previous section as Word does. Every DOCX page records its `section_index`.
- Hyperlinks, comments and tracked-change counts.
- Package metadata from `docProps/core.xml` and `docProps/app.xml`: title, author, subject and the authoring application.
- Deterministic pagination and geometry per section, honouring explicit page breaks, `pageBreakBefore`, `keep-with-next`, `keep-lines` and widow/orphan control, which applies unless a document default, style or paragraph disables `widowControl`. Paragraphs, headings, list items and notes split by line across pages; such a block keeps one identifier, its first page and bounding box, and page-local `continuations` whose `text_start_char` locates each later fragment in the block text.
- Headers and footers projected per page from the section in effect, with `PAGE`, `NUMPAGES` and `SECTIONPAGES` fields resolved per page, including decimal, roman and letter page-number formats. Other header and footer fields keep their cached result with a diagnostic.
- Paragraph formatting from the style cascade and direct properties: alignment (`w:jc`), spacing before and after and automatic line spacing (`w:spacing`), and left, right, first-line and hanging indentation (`w:ind`).
- Unknown body elements are preserved as opaque nodes with a diagnostic; they are never dropped silently.

### PDF

- A native parser with no third-party document engine at runtime: cross-reference tables, cross-reference streams, hybrid `XRefStm`, object streams and `Prev` chains.
- Stream filters, page tree, page resources and content streams.
- Identical dictionary duplicates are explicitly normalized with source-position diagnostics. Conflicting values remain typed errors; real-valued duplicates require source identity rather than approximate floating-point equality. The normalization budget is bounded to 1024 distinct source occurrences.
- `PDF_DICTIONARY_DUPLICATE_NORMALIZED` records that identical entries were retained as one dictionary value without modifying source bytes or selecting a conflicting interpretation.
- Text extraction with encoding and `ToUnicode` resolution, embedded TrueType, Type 1 and supported CFF outlines, `Identity-H` CID fonts and CID-to-GID mapping. Simple embedded fonts use declared PDF widths.
- Paragraph and heading reconstruction with per-object confidence.
- Table inference with an explicit detector name and confidence score.
- Unruled inference uses `alignment-v2`: word grouping, repeated left/right edges, whitespace gutters and evidence-based header rows. Title/prose fragments without tabular evidence remain ordinary text. Short ambiguous textual grids require review; confidence scores are heuristics, not measured accuracy probabilities. Candidate grids are bounded to 262144 positions and failures propagate without partial tables.
- Form XObjects are traversed: their content stream is parsed with the invoking graphics state composed with the form `/Matrix`, and their text, geometry and nested forms reach the IR. Cycles and nesting beyond 12 levels fail closed.
- Encrypted documents through the standard security handler: RC4 40/128-bit files, V4/R4 `AESV2` files and V5/R5-R6 `AESV3` (AES-256) files are supported, including `/Perms` integrity validation, `/CF` (`/StmF`, `/StrF`, `/EFF`), `EncryptMetadata`, encrypted object streams, per-object `/Crypt` filter overrides and RFC 4013 SASLprep UTF-8 password normalization. A document whose user password is empty — the common permission-only case — opens directly; otherwise the correct password is supplied through the CLI's bounded `--password-file` or the library API. The secret itself never appears in process arguments, output, traces or proof bundles.
- Document information from the trailer `/Info` dictionary, decoding both UTF-16BE and PDFDocEncoding strings. An absent dictionary is reported as unknown rather than filled in with the engine's own name.
- Shading (`sh`) and shading patterns (`PatternType 2`) paint function-based (`ShadingType 1`), axial (`ShadingType 2`) and radial (`ShadingType 3`) gradients deterministically in fill and stroke paths; mesh shadings (`ShadingType 4`–`7`) and unsupported pattern graphics-state entries report `PDF_SHADING_UNSUPPORTED` or `PDF_PATTERN_PAINT_UNSUPPORTED`.
- Page annotations: `/Link` annotations with a `/URI` action or a `/Dest` destination become hyperlinks with page-local geometry, and every other annotation subtype becomes an `Annotation` overlay carrying its `/Contents` text. Link targets are never fetched.

### Operations

Ingestion has a single boundary, `docsight-ingest`, which detects the format, dispatches to the parser and returns the normalized IR. Every operation below reads that IR. Format-specific types appear only where a raster or trace backend is genuinely required: PDF rasterization, PDF tracing, and the degraded `inspect` path for a PDF that cannot be fully converted.

- Navigation and structure: `inspect`, `outline`, `overview`, `peek`, `focus`, `context`, `page`.
- Text and tables: `text`, `tables`, `table` (JSON, Markdown, CSV, TSV, HTML).
- Resources and links: `images`, `links`. Link targets are reported, never fetched.
- Geometry: page-local points at 1/72 inch with the page origin at the top-left, used identically by geometry, render, crop, hit-testing and diff.
- Raster output: `render` (page PNG or streaming SVG, with optional `--debug-boxes` and `--labels` overlays), `contact-sheet` (bounded deterministic PNG index for explicitly selected pages) and `crop` (page region or object region derived from its bounding box). Embedded PNG and JPEG images from DOCX and supported PDF Image XObjects (DCTDecode/JPEG, 8-bit FlateDecode in DeviceRGB and DeviceGray) are decoded locally and drawn into their figure box; unsupported DOCX images fail closed without an artifact; unsupported PDF images are reported with typed diagnostics; text, lines, boxes, table borders and fills are drawn from the same display list at any supported DPI.
- Diagnostics and explanation: `doctor` (including `doctor fonts [path]`) reports bundled and configured font inventory, resolution status, platform sandbox capabilities and optional read-only cache status; `explain` reports object provenance, style chain, table geometry, related records and optional `--layout` causality (`fixed_pdf_geometry` for PDF).
- Search: `find` returns every literal or regex occurrence at the finest object granularity the IR holds — a table is searched cell by cell — with the matched character range, surrounding context, page, bounding box, source, confidence and the diagnostics that affect that object. Results can be narrowed by object kind, page range and a page region, and are bounded with deterministic continuation. Regular expressions run in guaranteed linear time.
- Spatial and structural selection: `query` (DQL with `above`, `below`, `inside`, `overlaps`, `nearest`, `distance-to`), `hit` (point or region to objects), `resolve` (ranked descriptor matching with explainable components).
- Object addressing is closed: every object identifier any command emits — block, table cell, nested block, overlay or hyperlink — is accepted by `evidence`, `context` and `crop`. An object without geometry of its own fails with a typed error that names the anchoring block to use instead.
- Evidence and reproducibility: `evidence`, `coverage`, `fingerprint`, `bundle`, `verify`, `replay`. Coverage reports text, structure, geometry, visual and resource fidelity per page and for the whole document, plus `unsupported_feature_count`, so a caller can tell how much of the document was actually interpreted.
- Comparison: `diff` at package, semantic and visual levels.
- Machine contract: `capabilities`, plus `--agent` JSON and `--ndjson` streaming with `--max-bytes`, `--max-items`, `--text-limit`, `--select`, `--budget`, `--warning-mode` and deterministic continuation tokens. Local multi-operation execution: `batch` reads NDJSON operations from stdin against a shared session cache with per-line error isolation and single-worker `--sandbox` support. Protocol integration: the `mcp` command (`mcp --policy <file>`) on stdio for MCP clients, with mandatory per-call isolation, authorized roots and tools, bounded messages and host-only credential files. MCP results declare `docsight.mcp/v2` and label document content as untrusted. The discoverable `pdf_password` contract declares the file transport, distinct before/after files for `diff`, the 127-byte limit and fail-closed behavior for encrypted PDFs.
- Interactive setup: `completions` generates deterministic scripts for Bash, Elvish, Fish, PowerShell and Zsh; `update` checks GitHub Releases for newer packages and verifies SHA-256 checksums and release manifests before replacing the executable. Both are intentionally human-only and reject agent, sandbox or machine-output flags; interactive TTY startup update checks never run in `--agent`, `--ndjson`, `mcp`, `batch`, `--sandbox` or non-TTY invocations.
- Process isolation: `--sandbox` on Linux, macOS and Windows, failing closed on platforms where enforcement is unavailable.
- Document IR cache: opt-in `--cache-dir` persists canonical semantic IR between invocations for `inspect`, `outline`, `text`, `tables`, `table`, `page`, `images`, `links`, `evidence`, `coverage`, `hit`, `query`, `find`, `overview`, `focus`, `peek`, `context` and `resolve`. The key covers the exact document SHA-256 and format, the SHA-256 of the running executable, the engine version, the IR schema version, the layout profile and the layout font fingerprint. Writes are atomic, entries are validated in full before use, retention is governed by OS disk pressure by default with opt-in limits via `--cache-max-bytes` and `--cache-max-entries`, and output is byte-identical with or without the cache. Under `--sandbox` the parent process owns the cache and validates what the worker returns. `cache` reports, verifies, prunes or clears the directory.

### Diagnostics and errors

- Typed diagnostics with a stable code, severity, message, consequence and the affected object or page.
- Structured errors on stderr with the exit codes `0`, `2`, `10`, `11`, `12`, `13`, `20`, `21`, `30` and `40`, decidable without string matching.
- Documents whose password is unknown are rejected with exit code `12`; nothing is guessed.

---

## Partial

Behaviour in this section works, but is not source-faithful. Each item is reported at runtime through the listed diagnostic code, and reduces the corresponding fidelity dimension in `inspect` and `coverage`.

### DOCX

| Limitation | Diagnostic |
| --- | --- |
| Missing `sectPr`; a default Letter section is synthesized | `DOCX_SECTION_DEFAULTED` |
| Missing section geometry values use declared deterministic defaults | `DOCX_SECTION_GEOMETRY_DEFAULTED` |
| Widow/orphan control is relaxed only when the declared constraint cannot fit on an empty page | `DOCX_WIDOW_CONTROL_RELAXED` |
| A block taller than the content area overflows the page | `DOCX_BLOCK_TALLER_THAN_PAGE` |
| Anchored footnotes exceed available page height and are clamped to the page margins | `DOCX_FOOTNOTE_OVERFLOW` |
| Table cell content exceeds an exact `trHeight` row height and is clipped to the row bounds | `DOCX_ROW_CONTENT_CLIPPED` |
| A floating DrawingML anchor places an image or basic shape at its anchored offset, approximating text wrap around the object | `DOCX_FLOATING_WRAP_APPROXIMATED` |
| A body complex field starts with `begin` without a closing `end`; buffered instruction-phase text is preserved | `DOCX_COMPLEX_FIELD_UNCLOSED` |
| A font family resolved through a declared `fontTable.xml` `altName` substitute instead of its primary name | `DOCX_FONT_ALT_NAME_USED` |
| A header or footer reference cannot be resolved to an available package part | `DOCX_HEADER_FOOTER_UNRESOLVED` |
| Unsupported header or footer fields retain their cached source result, which can be stale | `DOCX_HEADER_FOOTER_FIELD_CACHED` |
| Unsupported complex DrawingML shapes (custom geometry, non-basic presets, rotations, flips, missing/invalid dimensions, unsupported color transforms, or non-empty fills/effects) are preserved as `Shape` blocks without visual projection | `DOCX_SHAPE_VISUAL_OMITTED` |
| Layout is computed from source formatting and normalized bundled fonts, not validated as identical to an authoring application | `DOCX_LAYOUT_PAGINATED` |
| Source fonts are projected into fixed bundled roles; source names remain in the IR, while appearance, pagination and coordinates belong to the normalized view | `DOCX_FONT_NORMALIZED` |
| An embedded image is neither a supported PNG nor JPEG, or its bytes fail strict decoding, so rendering fails explicitly without replacement pixels; the diagnostic names the detected format or decoding failure | `DOCX_IMAGE_RASTER_UNAVAILABLE` |
| An image relationship cannot be resolved | `DOCX_IMAGE_UNRESOLVED` |
| Numbering definitions or formats cannot be resolved | `DOCX_NUMBERING_UNRESOLVED`, `DOCX_NUMBERING_FORMAT_MISSING` |
| Run-level elements that are not interpreted, so paragraph text may be incomplete | `DOCX_RUN_ELEMENT_UNSUPPORTED` |
| Body elements preserved as opaque nodes without semantic interpretation | `DOCX_BODY_ELEMENT_UNSUPPORTED` |
| Embedded objects and active content preserved inert, digest only | `DOCX_EMBEDDED_OBJECT_INERT`, `DOCX_ACTIVE_CONTENT_INERT` |
| A hyperlink target page cannot be resolved | `DOCX_LINK_PAGE_UNRESOLVED` |
| A spacing, indentation, page size or margin length is written as a decimal within 0.001 of a whole number of twentieths of a point and is read as that whole number; a length further from a whole number still rejects the document | `DOCX_MEASURE_ROUNDED` |
| A comment anchors to a block without canonical geometry, so its marker overlay has no bounding box | `DOCX_COMMENT_ANCHOR_GEOMETRY_MISSING` |
| A negative section vertical margin or header/footer distance is normalized to its absolute value | `DOCX_SECTION_NEGATIVE_MARGIN_NORMALIZED` |
| A header watermark was inferred from a behind-document diagonal text shape rather than explicit watermark markers | `DOCX_WATERMARK_INFERRED` |


DOCX layout never reads system/user font directories. Its normalized policy is selected before resolution, not after a missing-font error. Characters outside the declared face fail explicitly; no fonts are downloaded and no arbitrary glyphs are substituted. DOCX `text` reads semantic IR independently of layout and can extract unrenderable text. Static header/footer content controls are supported; bound controls fail explicitly without fetching external data.

Balanced columns and non-wrapping text flow around floating anchors remain partial; real Word fidelity requires reviewed reference renders, and internal golden agreement alone does not prove it.

Tracked changes record per-revision kind (`insert`, `delete`, `move_from`, `move_to`), author, date, text and block attribution alongside summary insertion and deletion counts.

### PDF

| Limitation | Diagnostic |
| --- | --- |
| A page paints only images and carries no text operators, so there is nothing to extract without OCR | `PDF_PAGE_HAS_NO_TEXT_LAYER` |
| A page contains glyphs drawn with invisible text rendering mode (`Tr == 3`), typical of OCR text overlays | `PDF_INVISIBLE_TEXT_LAYER` |
| A page combines high raster image coverage (`>= 70%`) with sparse visible text or invisible OCR text, advising visual inspection | `PDF_HYBRID_SCANNED_PAGE` |
| A shading resource (`sh`) uses an unsupported shading type or feature and is not painted | `PDF_SHADING_UNSUPPORTED` |
| An `ICCBased` color space was converted using its declared `/Alternate` color space instead of full ICC profile transformation (missing `/Alternate` fails closed) | `PDF_ICC_ALTERNATE_USED` |
| Page text was inferred as a watermark overlay from large diagonal or translucent background styling rather than an explicit watermark annotation or artifact | `PDF_WATERMARK_INFERRED` |
| Text whose font program provides no glyph outlines is still extracted, but rasterizing the page fails closed | `PDF_FONT_OUTLINE_MISSING` |
| Codes the `ToUnicode` CMap does not map are extracted as the replacement character | `PDF_TEXT_CODE_UNMAPPED` |
| Unsupported `ExtGState` entries are ignored for painting | `PDF_EXTGSTATE_IGNORED` |
| The document information dictionary is malformed, so title, author, subject, producer and dates are reported as unknown while text and structure are still read | `PDF_INFO_UNREADABLE` |
| The `%PDF-` header follows whitespace or NUL bytes within the first 1024 bytes, so byte offsets are read relative to the header; any other leading bytes reject the input as an unsupported format | `PDF_HEADER_OFFSET` |
| Soft masks, unsupported blend modes, patterns and unsupported colour spaces are ignored for painting | `PDF_SOFT_MASK_IGNORED`, `PDF_BLEND_MODE_UNSUPPORTED`, `PDF_PATTERN_PAINT_UNSUPPORTED`, `PDF_COLOR_SPACE_UNSUPPORTED` |
| Clipping text rendering modes extract text but do not clip | `PDF_CLIP_TEXT_VISUAL` |
| Negative font sizes extract text but do not reproduce the signed transform | `PDF_NEGATIVE_FONT_SIZE_VISUAL` |
| Strokes under a non-uniform transform use an area-preserving mean width | `PDF_NON_UNIFORM_STROKE_VISUAL` |

Structure is inferred, never authoritative: PDF paragraphs, headings and tables always carry a confidence value, and tables also carry the detector that produced them. Unsupported content operators fail closed with exit code `20` rather than guessing. Invalid or unsupported embedded programs are rejected instead of silently discarded, even if an independent encoding could decode their text. Type 1 and raw Type1C/CIDFontType0C CFF programs are supported; other FontFile3 representations remain unsupported. Unembedded fonts may still yield text with `PDF_FONT_OUTLINE_MISSING`, but painting fails without source outlines. Features affecting only painting expose their documented diagnostics.

### Operation-level diagnostics

These are not format limitations. They are the cases where a command can answer, but not completely, and says so.

| Limitation | Diagnostic |
| --- | --- |
| PDF structure is reconstructed, so blocks and tables are reported as inferred | `INFERRED_SEMANTICS`, `INFERRED_TABLE` |
| A semantic diff item rests on a reconstruction below full confidence | `LOW_CONFIDENCE_RECONSTRUCTION` |
| Visual diff evidence is limited because the compared pages are not source-faithful | `DIFF_VISUAL_EVIDENCE_LIMITED` |
| Cross-version lineage cannot be resolved to a single predecessor | `DIFF_LINEAGE_AMBIGUOUS` |
| Candidate generation for semantic diff pruned dense buckets exceeding deterministic fanout bounds | `DIFF_CANDIDATE_PRUNED` |
| A crop region extends past the object's assigned page and is clipped to it | `OBJECT_CROP_CLIPPED_TO_PAGE` |
| A render fingerprint could not be computed for an object | `RENDER_FINGERPRINT_UNAVAILABLE` |
| A trace does not carry complete decision data, so replay verifies what is available | `TRACE_DECISION_PARTIAL` |
| An object has no canonical geometry, so it is excluded from spatial results and counted | `SPATIAL_GEOMETRY_UNAVAILABLE` |
| `context` cannot assign a page to one canonical DOCX section | `CONTEXT_SECTION_UNAVAILABLE` |
| `context` has no object-level fidelity for an overlay | `CONTEXT_FIDELITY_UNAVAILABLE` |
| A cache entry failed validation, was moved to quarantine and the document was parsed again | `CACHE_ENTRY_QUARANTINED` |
| A cache sidecar index failed validation and was moved to quarantine; the query ran directly over the document IR | `CACHE_SIDECAR_QUARANTINED` |
| The configured MCP policy denies a tool or filesystem access; the operation is not performed | `ACCESS_DENIED` |
| The executable changed while a sandbox worker parsed the document, so its IR was not stored | `CACHE_RESULT_DISCARDED` |

### Images

For DOCX, embedded PNG is decoded across all standard bit depths (1, 2, 4, 8 and 16 bits per channel), non-interlaced and Adam7 interlaced, in greyscale, RGB, palette, greyscale with alpha or RGBA, including exact pre-scale `tRNS` transparency matching. JPEG is decoded strictly through a pinned pure-Rust adapter with platform-specific acceleration disabled, so malformed or non-conformant data is not accepted as visual evidence. GIF, BMP, TIFF, EMF, WMF and SVG parts are preserved with their digest and reported as unavailable for rasterization; rendering them fails explicitly.

For PDF, Image XObjects are decoded from DCTDecode (JPEG), JPXDecode, JBIG2Decode, CCITTFaxDecode and the lossless filter chain (Flate, LZW, RunLength, ASCII85, ASCIIHex) with 1-, 2-, 4-, 8- and 16-bit components. DeviceGray, DeviceRGB, DeviceCMYK, Indexed, CalGray, CalRGB and Lab color spaces are supported, including explicit `Decode` arrays, colour-key masks and soft masks. Unsupported color spaces, codecs, filter combinations and masks fail closed with exit code `20` instead of drawing a placeholder. DocSight does not perform OCR: scanned pages containing raster images without an underlying text layer continue to report `PDF_PAGE_HAS_NO_TEXT_LAYER`.

Figure scaling in the canonical `v1` visual profile is deterministic fixed-point/integer premultiplied filtering: exact 1:1 copy at native dimensions, area-weighted premultiplied box filtering on downscaled axes and premultiplied bilinear filtering on upscaled axes.

### Cross-cutting

- DrawingML basic shapes (`line`, `rect`, `roundRect`, `ellipse`) and `<wps:txbx>/<w:txbxContent>` textboxes project into canonical `Shape` blocks with geometry, fill, stroke, textbox text, raster/SVG output and display-list traces, while complex/custom/rotated shapes preserve structural identity with `DOCX_SHAPE_VISUAL_OMITTED`; DOCX header VML/DrawingML watermarks and PDF watermark annotations, `/Artifact /Watermark` marked content, and inferred watermarks produce `Watermark` overlays with provenance and confidence.
- Headers, footers and comment markers are DOCX-only and come from layout; `Annotation` overlays are PDF-only and come from page annotations.
- Annotation normal appearance streams (`/AP /N`, respecting `/AS` and `/F` Hidden/NoView flags) are rendered into annotation `/Rect` bounds in addition to contributing annotation geometry and text to the IR.
- Resource coverage counts figures and declared resources. A PDF whose content lives in an untraversed Form XObject therefore reports reduced resource coverage rather than silently reporting none.
- The `caption` DQL selector works for DOCX captions and Tagged PDF caption structure elements.
- The cache is opt-in and stores canonical document IR plus non-IR content-addressed artifact buckets for `render`, `crop`, `bundle` and `diff` (`contact-sheet`, `replay`, `verify` and `fingerprint` remain uncached). Without `--cache-key-file`, `--cache-dir` rejects `--password-file` so decrypted content is never persisted in plaintext.
- Without `--cache-key-file`, cache entries hold compressed document data in plaintext under owner-only directories (symlinks rejected). With opt-in `--cache-key-file`, IR entries, sidecars and artifact buckets are AEAD-encrypted (ChaCha20-Poly1305 with PBKDF2-HMAC-SHA256) and encrypted PDFs may be cached with keyed password binding without storing passphrases or plaintext on disk.
- A cache entry is bound to the document bytes in its key, so it is only ever served for that exact document, and it records whether it was produced in process or by a sandboxed worker. A document that compromised a sandboxed worker could still have a forged IR stored for its own bytes, which is why cache directories should not be shared between sources with different levels of trust.
- An entry is only reused by the identical executable. Upgrading or rebuilding DocSight turns existing entries into other-engine entries, which `cache prune` removes.

---

## Out of scope

These are not limitations to be fixed inside the current product. They are deliberate boundaries.

- **OCR and image understanding.** DocSight never infers text from pixels.
- **Document editing or authoring.** No writing, no conversion back to DOCX or PDF, no redaction.
- **Other Office formats.** No XLSX, no PPTX, no legacy binary `.doc`/`.xls`/`.ppt`.
- **Active content execution.** Macros, OLE objects, PDF JavaScript, embedded attachments and form actions are preserved inert or rejected; they are never executed.
- **Network behaviour.** No daemon, no server mode, no cloud rendering, no telemetry, no hyperlink fetching, no remote font or resource resolution.
- **External document engines.** No Word, LibreOffice, Excel, COM automation, `unoconv` or remote converter as a runtime dependency; no MuPDF or other third-party document interpreter in the binary. MuPDF may be used only as an optional external oracle during development.
- **Retrieval and question answering.** No RAG, no vector search, no embeddings, no natural-language queries over documents.
- **Word-identical rendering.** DocSight measures and publishes the fidelity it achieves; it does not claim to reproduce Word's or Acrobat's output pixel for pixel.
- **Password recovery.** Decryption requires the correct password, or an empty user password where the document permits it. No guessing, dictionary search or owner-password circumvention.

---

## Related documents

- `BACKLOG.md` — what is deferred, split into v1, post-v1 and experimental.
- `AGENT_PROTOCOL.md` — the machine contract in detail.
- `AGENTS.md` — engineering rules for changing any of the above.
