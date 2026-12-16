; lanternfish-nav supplement definitions for JavaScript (Apache-2.0).
; The stock query tags a declarator only when its value is a function.
; A declarator the stock query already tags keeps the stock kind (the
; earliest pattern wins for one name range).

(lexical_declaration
  (variable_declarator
    name: (identifier) @name) @definition.variable)

(variable_declaration
  (variable_declarator
    name: (identifier) @name) @definition.variable)

(field_definition
  property: (property_identifier) @name) @definition.field
