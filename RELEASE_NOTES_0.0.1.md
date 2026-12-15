# DocSight 0.0.1

Local, headless, deterministic DOCX and PDF inspection for agents and terminals. Offline. No Word, LibreOffice, COM automation, or network access.

## Documents

- DOCX and PDF detection by magic bytes.
- DOCX paragraphs, headings, list items, structural tables, figures, footnotes, endnotes, comments, tracked-change counts, hyperlinks, and package metadata.
- DOCX styles, numbering, multicolumn flow, sections, page size, orientation, margins, headers, footers, page-number fields, and pagination with keep-with-next, keep-lines, widows, and orphans.
- PDF cross-reference tables, cross-reference streams, hybrid xrefs, object streams, page trees, stream filters, content streams, and Form XObjects.
- PDF paragraphs, headings, tables, annotations, links, metadata, and encryption through the standard security handler (RC4 40/128-bit and AESV2).
- DOCX PNG and JPEG images.
- PDF images: DCTDecode, JPXDecode, JBIG2Decode, CCITTFaxDecode, FlateDecode, LZWDecode, RunLengthDecode, ASCII85Decode, and ASCIIHexDecode; DeviceGray, DeviceRGB, DeviceCMYK, Indexed, CalGray, CalRGB, and Lab color spaces.
- PDF text extraction from embedded text layers.

## Document IR

- One normalized, immutable `Document` IR for DOCX and PDF.
- Content-addressed document identity.
- Deterministic object identifiers from document digest, origin, and normalized semantic path.
- Canonical ordering by page, reading order, and identifier.
- Provenance, confidence, page, bounding box, z-index, and reading order on visible blocks.
- Versioned IR schema and engine version.
- Typed diagnostics with code, severity, message, consequence, and affected page or object.

## Geometry

- PDF points at 1/72 inch.
- Page-local coordinates.
- Top-left origin.
- Shared transforms for geometry, rendering, cropping, hit testing, and diffing.

## Structure and text

- `inspect`, `outline`, `text`, `page`, `images`, and `links`.
- Reading-order blocks and continuations across pages.
- Table grid, spans, nested content, cell text, and cell geometry for DOCX.
- Inferred PDF tables with detector identity and confidence.
- JSON, Markdown, CSV, TSV, and HTML table export.

## Layout

- Deterministic DOCX pagination.
- Section geometry, headers, footers, page numbering, and page fields.
- Paragraph, heading, list, table, and figure placement.
- Bounding boxes and page-local continuations for split blocks.
- No system font discovery; bundled fonts and declared fallback policy.

## Rendering

- Deterministic PNG page rendering.
- Page and object crops from bounding-box geometry.
- Bounded contact sheets for selected pages.
- Embedded image drawing.
- PNG artifacts with provenance metadata.
- Atomic artifact publication and rollback.

## Search and retrieval

- Literal search.
- Regular-expression search.
- Spatial DQL selectors: `above`, `below`, `inside`, `overlaps`, `nearest`, and `distance-to`.
- Point and region hit testing.
- Ranked descriptor resolution with explainable component scores.
- Page, object, and section navigation.

## Navigation

- `overview`, `peek`, `focus`, and `context`.
- Bounded headings, tables, figures, and semantic neighborhoods.
- Object identifiers accepted across `evidence`, `context`, and `crop`.

## Evidence and verification

- Object provenance and fidelity records.
- Per-page and document coverage.
- Reproducibility fingerprints.
- Self-contained proof bundles.
- Offline bundle verification.
- Deterministic trace replay.
- Artifact digests and SHA-256 identities.

## Comparison

- Package, semantic, and visual document diff.
- Cross-version lineage.
- Self-diff identity.
- Visual diff artifacts.

## Cache

- Opt-in content-addressed document IR cache.
- Keys bound to document bytes, executable digest, engine version, IR schema, layout profile, and font fingerprint.
- Atomic writes.
- Full entry validation.
- LRU eviction by byte and entry limits.
- Quarantine for invalid entries.
- `cache stats`, `cache verify`, `cache prune`, and `cache clear`.
- Cache reuse with byte-identical output.

## CLI

- `capabilities`, `completions`, `inspect`, `outline`, `text`, `tables`, `table`, `page`, `render`, `contact-sheet`, `crop`, `images`, `links`, `diff`, `fingerprint`, `evidence`, `bundle`, `replay`, `verify`, `coverage`, `hit`, `query`, `find`, `overview`, `focus`, `peek`, `context`, `cache`, `resolve`, and `mcp`.
- Human and `--agent` output.
- JSON and NDJSON output.
- `--max-bytes`, `--max-document-bytes`, `--budget`, `--budget-profile`, `--max-items`, `--text-limit`, `--continue`, and `--select`.
- Deterministic continuation tokens.
- Structured diagnostics on stderr.
- Exit codes `0`, `2`, `10`, `11`, `12`, `13`, `20`, `21`, `30`, and `40`.
- `--sandbox` process isolation.
- `--password-file`, `--password-before-file`, and `--password-after-file`.
- `--cache-dir`, `--cache-max-bytes`, and `--cache-max-entries`.

## MCP

- MCP server on stdio via `docsight mcp --policy <file>`.
- Mandatory per-call isolation.
- Authorized roots and tools.
- Bounded messages.
- Untrusted document content labels.
- Host-only credential files.
- 21 tools: `inspect_document`, `search_document`, `get_page`, `get_region`, `compare_documents`, `verify_document`, `get_evidence`, `replay_bundle`, `get_overview`, `get_outline`, `get_text`, `get_images`, `get_links`, `list_tables`, `get_table`, `get_context`, `resolve_target`, `get_peek`, `get_focus`, `render_crop`, and `create_bundle`.

## Security

- Offline operation.
- No network access.
- No hyperlink fetching.
- No macros, OLE objects, PDF JavaScript, embeddings, or attachments executed.
- External XML entities disabled.
- Bounded document size, archive entries, compression ratio, XML depth, token size, path segments, pages, annotations, and layout iterations.
- OPC path normalization and traversal rejection.
- Image dimensions and decoded buffers validated before allocation.
- Untrusted content handled as data.
- Password transport through bounded files, never process arguments.
- Password limits of 127 bytes.
- Secrets excluded from JSON, traces, and proof bundles.

## Reproducibility

- Byte-identical JSON and artifacts for the same document bytes, engine version, backends, fonts, and options.
- Canonical serialization.
- Stable ordering.
- Content-addressed cache keys.
- Reproduction fingerprints.
- Deterministic IDs.
- Identical output across repeated and parallel executions.

## Platforms

- Windows x86_64.
- Linux x86_64.
- Linux aarch64.
- macOS x86_64.
- macOS aarch64.
- Rust 1.96 toolchain for source builds.
- No Rust toolchain required to run release binaries.

## Licensing

- MIT OR Apache-2.0.
