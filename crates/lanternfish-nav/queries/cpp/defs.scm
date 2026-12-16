; lanternfish-nav supplement definitions for C++ (Apache-2.0).
; The stock query has no macros and no variables (docs/design/nav.md §2
; F13). Variables are tagged where they are file-scope declarations: under
; the translation unit, a preprocessor conditional (header guards), or a declaration list (extern "C"
; blocks and namespace bodies).
; Locals inside function bodies are left to the `code` role.

(preproc_def
  name: (identifier) @name) @definition.macro

(preproc_function_def
  name: (identifier) @name) @definition.macro

(enumerator
  name: (identifier) @name) @definition.constant

(union_specifier
  name: (type_identifier) @name
  body: (_)) @definition.class

(field_declaration
  declarator: (field_identifier) @name) @definition.field

(field_declaration
  declarator: (pointer_declarator
    declarator: (field_identifier) @name)) @definition.field

(field_declaration
  declarator: (array_declarator
    declarator: (field_identifier) @name)) @definition.field

(translation_unit
  (declaration
    declarator: (identifier) @name) @definition.variable)

(translation_unit
  (declaration
    declarator: (init_declarator
      declarator: (identifier) @name)) @definition.variable)

(translation_unit
  (declaration
    declarator: (pointer_declarator
      declarator: (identifier) @name)) @definition.variable)

(translation_unit
  (declaration
    declarator: (init_declarator
      declarator: (pointer_declarator
        declarator: (identifier) @name))) @definition.variable)

(translation_unit
  (declaration
    declarator: (array_declarator
      declarator: (identifier) @name)) @definition.variable)

(translation_unit
  (declaration
    declarator: (init_declarator
      declarator: (array_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_ifdef
  (declaration
    declarator: (identifier) @name) @definition.variable)

(preproc_ifdef
  (declaration
    declarator: (init_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_ifdef
  (declaration
    declarator: (pointer_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_ifdef
  (declaration
    declarator: (init_declarator
      declarator: (pointer_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_ifdef
  (declaration
    declarator: (array_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_ifdef
  (declaration
    declarator: (init_declarator
      declarator: (array_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_if
  (declaration
    declarator: (identifier) @name) @definition.variable)

(preproc_if
  (declaration
    declarator: (init_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_if
  (declaration
    declarator: (pointer_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_if
  (declaration
    declarator: (init_declarator
      declarator: (pointer_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_if
  (declaration
    declarator: (array_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_if
  (declaration
    declarator: (init_declarator
      declarator: (array_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_else
  (declaration
    declarator: (identifier) @name) @definition.variable)

(preproc_else
  (declaration
    declarator: (init_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_else
  (declaration
    declarator: (pointer_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_else
  (declaration
    declarator: (init_declarator
      declarator: (pointer_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_else
  (declaration
    declarator: (array_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_else
  (declaration
    declarator: (init_declarator
      declarator: (array_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_elif
  (declaration
    declarator: (identifier) @name) @definition.variable)

(preproc_elif
  (declaration
    declarator: (init_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_elif
  (declaration
    declarator: (pointer_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_elif
  (declaration
    declarator: (init_declarator
      declarator: (pointer_declarator
        declarator: (identifier) @name))) @definition.variable)

(preproc_elif
  (declaration
    declarator: (array_declarator
      declarator: (identifier) @name)) @definition.variable)

(preproc_elif
  (declaration
    declarator: (init_declarator
      declarator: (array_declarator
        declarator: (identifier) @name))) @definition.variable)

(declaration_list
  (declaration
    declarator: (identifier) @name) @definition.variable)

(declaration_list
  (declaration
    declarator: (init_declarator
      declarator: (identifier) @name)) @definition.variable)

(declaration_list
  (declaration
    declarator: (pointer_declarator
      declarator: (identifier) @name)) @definition.variable)

(declaration_list
  (declaration
    declarator: (init_declarator
      declarator: (pointer_declarator
        declarator: (identifier) @name))) @definition.variable)

(declaration_list
  (declaration
    declarator: (array_declarator
      declarator: (identifier) @name)) @definition.variable)

(declaration_list
  (declaration
    declarator: (init_declarator
      declarator: (array_declarator
        declarator: (identifier) @name))) @definition.variable)

(namespace_definition
  name: (namespace_identifier) @name) @definition.module

; C++17 nested namespaces: `namespace a::b::c {}` defines each of a, b, c.
; The specifier nests to the right; four levels are spelled out. Anchored
; to namespace_definition so `namespace fs = std::filesystem;` is not one.

(namespace_definition
  name: (nested_namespace_specifier
    (namespace_identifier) @name)) @definition.module

(namespace_definition
  name: (nested_namespace_specifier
    (nested_namespace_specifier
      (namespace_identifier) @name))) @definition.module

(namespace_definition
  name: (nested_namespace_specifier
    (nested_namespace_specifier
      (nested_namespace_specifier
        (namespace_identifier) @name)))) @definition.module

(namespace_definition
  name: (nested_namespace_specifier
    (nested_namespace_specifier
      (nested_namespace_specifier
        (nested_namespace_specifier
          (namespace_identifier) @name))))) @definition.module

; Out-of-line member definitions. The stock query has only a one-level
; qualifier with a namespace_identifier scope (`void Baz::qux()`). These add
; any scope (a template_type such as `Foo<T>::bar`, or none: `::f`) and
; nested qualifiers (`outer::inner::deep`, whose `name` is itself a
; qualified_identifier), up to five levels. Deeper qualifiers stay `code`.

(function_declarator
  declarator: (qualified_identifier
    name: (identifier) @name)) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (identifier) @name))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (qualified_identifier
        name: (identifier) @name)))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (qualified_identifier
        name: (qualified_identifier
          name: (identifier) @name))))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (qualified_identifier
        name: (qualified_identifier
          name: (qualified_identifier
            name: (identifier) @name)))))) @definition.method

; Destructors: `~Foo() {}` in a class body and `Foo::~Foo() {}` out of line
; (same qualifier depths). The def is the class name after the `~`.

(function_declarator
  declarator: (destructor_name
    (identifier) @name)) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (destructor_name
      (identifier) @name))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (destructor_name
        (identifier) @name)))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (qualified_identifier
        name: (destructor_name
          (identifier) @name))))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (qualified_identifier
        name: (qualified_identifier
          name: (destructor_name
            (identifier) @name)))))) @definition.method

(function_declarator
  declarator: (qualified_identifier
    name: (qualified_identifier
      name: (qualified_identifier
        name: (qualified_identifier
          name: (qualified_identifier
            name: (destructor_name
              (identifier) @name))))))) @definition.method

(alias_declaration
  name: (type_identifier) @name) @definition.type
