; lanternfish-nav supplement definitions for Go (Apache-2.0).
; The stock var_spec / const_spec patterns carry no role capture, so they
; yield nothing (docs/design/nav.md §2 F13). The stock query already tags
; every type_spec as definition.type.

(var_spec
  name: (identifier) @name) @definition.variable

(const_spec
  name: (identifier) @name) @definition.constant

(field_declaration
  name: (field_identifier) @name) @definition.field

(method_elem
  name: (field_identifier) @name) @definition.method

(type_alias
  name: (type_identifier) @name) @definition.type
