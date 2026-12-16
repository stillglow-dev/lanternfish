; lanternfish-nav supplement definitions for Python (Apache-2.0).
; The stock query tags only module-level `name = ...` as a constant.

(module
  (expression_statement
    (assignment
      left: (pattern_list
        (identifier) @name)) @definition.variable))

(class_definition
  body: (block
    (expression_statement
      (assignment
        left: (identifier) @name) @definition.field)))

(class_definition
  body: (block
    (expression_statement
      (assignment
        left: (pattern_list
          (identifier) @name)) @definition.field)))
