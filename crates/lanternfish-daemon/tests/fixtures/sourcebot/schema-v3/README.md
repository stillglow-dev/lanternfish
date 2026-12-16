# Sourcebot v3 configuration schema (fixture)

The fifteen `*.json` files are `schemas/v3/` of Sourcebot at release
v6.1.3 (commit `2c8332808ebf04678a63ccc037e7b3dc888bd7ab`), unchanged.
They are under the MIT License; `LICENSE.md` is that tree's licence file,
also unchanged ("Copyright (c) 2026 Taqla, Inc.").

They are a test fixture: nothing reads them at run time.

- `gen_table.py` (development-time, not part of the build) writes
  `src/sbimport/schema_table.rs`, the constraints of these files without
  their descriptions, examples or defaults:
  `python3 gen_table.py > ../../../../src/sbimport/schema_table.rs`.
  It stops on any keyword or regular expression it does not know.
- `tests/sb_import_schema.rs` checks that the committed table is exactly
  these files: every schema object, every checked keyword and every
  `$ref`.

The importer uses the table as described in its design notes (not published).
