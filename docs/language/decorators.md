# Decorators

Decorators transform a function, method, or class immediately after it is
defined.

## Syntax

Write each decorator as `#[expr]` on the lines immediately before the
declaration:

```
#[trace]
pub def build path
  echo "building $path"
```

The decorator expression can be any function, including a call that
configures and returns a decorator:

```
#[test]
def default_name()
  nil

#[test name: "custom_name"]
def renamed()
  nil
```

One `#[...]` can hold several decorators, separated by commas as array literal
elements are. A trailing comma is allowed, and the list can continue onto
further lines inside the brackets:

```
#[test, vfs windows: false]
def reads_back()
  nil
```

Each decorator is written out: `...` spreads and `for` or `if` elements aren't
allowed, and `#[]` is an error.

## Valid Positions

Decorators are valid in four places:

- Before a top-level `def`
- Before a top-level `class`
- Before a `def` inside a class body
- Before a `field` inside a class body, restricted to the prelude `class` and
  `static` decorators

They are not valid before an `@def` overload, which describes its implementation
(see [Overloads](../types/functions.md#overloads)), or before `let` or other
statements.

`pub` goes after any decorators:

```
#[getter]
pub def port self
  self.#port
```

## Semantics

Each decorator expression is evaluated in the surrounding scope before the
function, method, or class value is bound to its name.

After the value is created, decorators are applied from bottom to top. Each
decorator receives the current value and returns the replacement value to bind.

```
#[outer]
#[inner]
def work()
  nil
```

Conceptually, this binds `work` to `outer(inner(<function value>))`. The same
ordering applies to classes and methods.

Decorators sharing brackets are ordered as if each were on its own line, so
`#[outer, inner]` means the same as the example above. Their expressions are
evaluated from top to bottom and left to right, and the first is outermost.

## Function Decorators

A decorator is usually a function that accepts the defined function and returns
either the same function or a wrapped replacement.

```playground
let commands = []

def command name
  do |func|
    commands.push [name, func]
    func

#[command "build"]
def build()
  echo building
```

`command` runs when `build` is defined, not when `build()` is called.

Decorator factories are ordinary functions. `command "build"` evaluates first
and returns the actual decorator.

## Class Decorators

Class decorators work the same way, but receive the class object:

```playground
let registry = {}

def register type
  registry[str(type)] = type
  type

#[register]
pub class Job
  pub field name = ""

echo $registry
```

This is useful for registries, metadata attachment, or replacing the class with
an adapted version.

The prelude's `abstract` and `final` decorators return the class after
forbidding instances or subclasses of it, `unsealed` returns it after letting
other modules inherit from it, and `exhaustive` returns it after marking its
direct subclasses as its only kinds. See
[Abstract Classes](./classes.md#abstract-classes),
[Sealed Classes](./classes.md#sealed-classes),
[Final Classes](./classes.md#final-classes) and
[Exhaustive Classes](./classes.md#exhaustive-classes). Use them only to decorate
a class declaration: once the class is defined, they raise a
[`StateError`](std.StateError).

## Method Decorators

Method decorators receive the method function and return the value to install in
the class under that name.

The prelude's `getter` and `setter` decorators make a method a computed field's
getter or setter. Each wraps a callable, which the class calls on each read or
write of the field. Another decorator makes a computed field by returning
`getter` or `setter` applied to a callable of its own, typed as a
[`Getter`](std.Getter) or [`Setter`](std.Setter).

```playground
#> import test:
#>   - assert_eq
class Config
  field port = 8080

  #[getter]
  pub def port self
    self.#port

  #[setter]
  pub def port self value
    self.#port = value

let config = Config()
config.port = 9090
assert_eq $config.port 9090
```

The prelude's `abstract` decorator makes a method abstract: calling it raises an
error until a subclass overrides it. See
[Abstract Classes](./classes.md#abstract-classes).

## Type Checking

The checker types a public `def`, `class`, or method of a public class as what
its decorators give, found from the decorators' own types without running them.
An importer may read the module from its typelib, so the type must be one a
typelib can write:

- It names only types its module or another exports.
- A generic or overloaded function, or a class object, is the whole value, not
  part of another type.

Otherwise the checker warns, and the declaration's value is `Unknown`. An
overloaded function's decorators must give a function, which its overloads
describe.

## Member Scope Decorators

`class` and `static` place a member in the class-level namespace rather than
the instance namespace. They apply to both `def` and `field`, and they are the
only decorators a `field` accepts:

```playground
#> import test:
#>   - assert_eq
class Registry
  #[class]
  pub field entries = []

  #[static]
  pub def create()
    Registry()

Registry.entries.push $Registry.create()
assert_eq $Registry.entries.len 1
```

On a `field` these are pure scope annotations resolved at compile time, so they
must name the prelude bindings — a shadowed `class` or `static` is rejected
rather than silently ignored. See
[Class and Static Members](./classes.md#class-and-static-members).
