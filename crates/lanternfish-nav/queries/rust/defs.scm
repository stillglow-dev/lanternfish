; lanternfish-nav supplement definitions for Rust (Apache-2.0).
; Forms the stock tags.scm misses (docs/design/nav.md §2 F13, §4.2).
; Role captures follow the tags conventions: @definition.<kind> with an
; inner @name.

(const_item
  name: (identifier) @name) @definition.constant

(static_item
  name: (identifier) @name) @definition.variable

(enum_variant
  name: (identifier) @name) @definition.constant

(field_declaration
  name: (field_identifier) @name) @definition.field

(function_signature_item
  name: (identifier) @name) @definition.method

(associated_type
  name: (type_identifier) @name) @definition.type
