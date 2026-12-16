; lanternfish-nav supplement definitions for TypeScript and TSX (Apache-2.0).
; The TypeScript tags.scm covers only TS-specific nodes (no
; function_declaration, docs/design/nav.md §2 F13), so the runner prepends
; the JavaScript stock tags query to it; this file adds the rest.

(lexical_declaration
  (variable_declarator
    name: (identifier) @name) @definition.variable)

(variable_declaration
  (variable_declarator
    name: (identifier) @name) @definition.variable)

(class_declaration
  name: (type_identifier) @name) @definition.class

(enum_declaration
  name: (identifier) @name) @definition.enum

(enum_body
  name: (property_identifier) @name) @definition.constant

(enum_assignment
  name: (property_identifier) @name) @definition.constant

(type_alias_declaration
  name: (type_identifier) @name) @definition.type

(public_field_definition
  name: (property_identifier) @name) @definition.field

(property_signature
  name: (property_identifier) @name) @definition.field

(internal_module
  name: (identifier) @name) @definition.module
