# Classes

A class bundles data together with methods that act on it. Classes can inherit
from one or more parents, and special methods let their instances work with
built-in operators, `for` loops and other language features.

## Defining a Class

`class` takes a name and an indented body of fields and methods:

```playground
#> import test:
#>   - assert_eq
class Point
  pub field x = 0
  pub field y = 0

  def (init) self x y
    self.x = x
    self.y = y

  pub def length_squared self
    (self.x * self.x + self.y * self.y)

let p = Point 3 4
assert_eq $p.x 3
assert_eq $p.length_squared() 25
```

A method's first parameter, conventionally named `self`, receives the instance.
Calling a class creates an instance and passes the arguments to its
constructor, `(init)`, a [special method](#special-method-reference). `pub`
makes a member usable outside the class.

Classes may be defined only at the top level of a module or script.

### Fields

A `field` declaration may name several fields. A field without a default starts
as `nil`. Defaults are evaluated for each new instance, once per field, so each
field below gets its own array:

```playground
#> import test:
#>   - assert_eq
class Pair
  pub field label
  pub field left right = []

let p = Pair()
p.left.push 1
assert_eq $p.label nil
assert_eq $p.left [1]
assert_eq $p.right []
```

## Visibility

Members are private unless declared `pub`. Inside the class, a private member
is reached with `.#` instead of `.`:

```playground
#> import test:
#>   - assert_eq
class BankAccount
  field balance = 0

  def (init) self initial
    self.#balance = initial

  def check _self amount       # private method
    if (amount <= 0)
      throw std.ValueError "invalid amount: $amount"

  pub def deposit self amount
    self.#check $amount
    self.#balance = (self.#balance + amount)

  pub def balance self
    self.#balance

let account = BankAccount 100
account.deposit 50
assert_eq $account.balance() 150
```

`.#` works only on a method's receiver, its first parameter, or on the class's
own name. It can't reach the private members of another instance, even one of
the same class.

`pub class` exports a class from a [module](./modules.md).

## Getters and Setters

The [`getter`](std.getter) and [`setter`](std.setter)
[decorators](./decorators.md) make a method compute a field, which is read and
written with ordinary field syntax:

```playground
#> import test:
#>   - assert_eq
class Temperature
  field celsius = 0

  #[getter]
  pub def fahrenheit self
    (self.#celsius * 9 / 5 + 32)

  #[setter]
  pub def fahrenheit self value
    self.#celsius = ((value - 32) * 5 / 9)

let t = Temperature()
assert_eq $t.fahrenheit 32
t.fahrenheit = 212
assert_eq $t.fahrenheit 212
```

A getter or setter runs to completion without suspending, and has a bounded
amount of work to do it in. One that runs out throws a `RuntimeError` where the
field is accessed, even if it catches the error itself.

## Inheritance

A class may specify parent classes. It inherits their fields and methods and may
override them. A parent's method may be invoked directly as
`impl(Parent).method`, passing `self` as the first argument (see
[Instance Methods Through `impl`](#instance-methods-through-impl)).

```playground
#> import test:
#>   - assert_eq
class Animal
  pub field name species

  def (init) self name species
    self.name = name
    self.species = species

  pub def describe self
    "$(self.name) is a $(self.species)"

class Dog: Animal
  pub field breed

  def (init) self name breed
    impl(Animal).(init) $self $name dog
    self.breed = breed

  pub def describe self
    "$(impl(Animal).describe self) ($(self.breed))"

let rex = Dog Rex "German Shepherd"
assert_eq $rex.name Rex
assert_eq $rex.describe() "Rex is a dog (German Shepherd)"
```

### Multiple Inheritance

Do supports multiple inheritance, but parent classes must be made explicitly
compatible by marking them with the
[`mixable`](../types/classes.md#disjoint-classes) decorator:

```playground
#> import test:
#>   - assert_eq
#> class Animal
#>   pub field name species
#>
#>   def (init) self name species
#>     self.name = name
#>     self.species = species
#>
#>   pub def describe self
#>     "$(self.name) is a $(self.species)"
#[mixable]
class Pet
  pub def category _self
    "companion"

class LoudDog: Animal Pet
  pub def describe self
    "$(impl(Animal).describe self)! pet=$(impl(Pet).category self)"

let rex = LoudDog Rex dog
assert_eq $rex.describe() "Rex is a dog! pet=companion"
```

Parents that aren't mixable must be related, one inheriting from the other, and
a mixable parent counts as its nearest superclass that isn't. Defining a class
that breaks this rule throws a [`TypeError`](std.TypeError). When parents
define the same
member, the earlier parent in the list wins. A class's own members always
override inherited ones.

### Vertical Supertypes

A long list of supertypes may be placed in an indented block. They may be
specified one per line with a leading `-`, or bin-packed, or both. A dedented
`do` ends the list and starts the body:

```
class Service:
  Base Logging
  - @Closeable
do
  pub field name
```

### Abstract Classes

The [`abstract`](std.abstract) decorator marks a class that exists to be
inherited from. Instantiating it throws a [`TypeError`](std.TypeError), but a
subclass works as usual:

```playground
#> import test:
#>   - assert_eq
#[abstract]
class Shape
  pub field name

  def (init) self name
    self.name = name

class Square: Shape
  pub field side

  def (init) self side
    impl(Shape).(init) $self square
    self.side = side

assert_eq $Square(3).name "square"
# Shape shape    # TypeError: Shape is abstract
```

Subclasses aren't abstract unless they're also decorated.

An abstract class may declare abstract methods for its subclasses to override.
An abstract method's body is `...`, and calling it throws an
[`UnsupportedError`](std.UnsupportedError):

```playground
#> import test:
#>   - assert_eq
#[abstract]
class Shape
  #[abstract]
  pub def area self
    ...

  pub def describe self
    "area $(self.area())"

class Square: Shape
  pub field side

  def (init) self side
    self.side = side

  pub def area self
    (self.side * self.side)

assert_eq $Square(3).describe() "area 9"
```

`abstract` combines with `getter`, `setter` and `class`, in either order, but
not with `static`, since a static method isn't inherited.

### Sealed Classes

A class is sealed by default: only the module that declares it can inherit from
it. Defining a subclass anywhere else throws a [`TypeError`](std.TypeError). The
[`unsealed`](std.unsealed) decorator lets any module inherit from a class, or
only the modules it names:

```
#[unsealed]
pub class Plugin

#[unsealed "shapes.flat" "shapes.solid"]
pub class Shape
```

Each name is a full module name, as `import` takes. Only direct inheritance is
checked, so an unsealed subclass of a sealed class can be subclassed anywhere.
Scripts and REPL input have no module name and count as one module.

Built-in types are sealed too, unless their signature shows `#[unsealed]`.

### Final Classes

The [`final`](std.final) decorator forbids subclassing a class, even in its own
module. Defining a subclass of a final class throws a
[`TypeError`](std.TypeError). A class can't be both final and unsealed.

```
#[final]
class Point
  pub field x y = 0

class Point3: Point   # TypeError: cannot inherit from final type
```

### Exhaustive Classes

The [`exhaustive`](std.exhaustive) decorator tells the type checker that a
class's direct subclasses are its only kinds, so a `match` over an abstract one
needs no fallback arm:

```playground
#> import test:
#>   - assert_eq
#[exhaustive]
#[abstract]
class Shape

class Circle: Shape
  pub field radius = 1

class Square: Shape
  pub field side = 1

def width shape @ Shape
  match shape
    Circle(c) => (c.radius * 2)
    Square(s) => s.side

assert_eq $width(Circle()) 2
```

It changes nothing at runtime. A class can't be both exhaustive and unsealed,
since other modules could then add more kinds. See
[Exhaustive Classes](../types/classes.md#exhaustive-classes) for what the
checker does.

## Type Inspection

`type` gives a value's class, or tests whether a value is an instance of a
class or its subclasses:

```
let rex = Dog Rex "German Shepherd"
assert_eq (type rex) $Dog
assert (type rex Dog)
assert (type rex Animal)
assert_not (type rex Str)
```

See [Basic Types](basic-types.md#type-inspection) for more on `type`.

## Class and Static Members

Members marked `#[class]` or `#[static]` belong to the class itself rather than
to its instances, and are reached through the class:

```playground
#> import test:
#>   - assert_eq
class Counter
  #[class]
  pub field count = 0

  #[class]
  pub def bump cls
    cls.count = (cls.count + 1)
    cls.count

assert_eq $Counter.count 0
assert_eq $Counter.bump() 1
```

A class method is passed the class it was reached through as its first
parameter, the way an instance method receives `self`. A static method takes no
additional argument:

```playground
#> import test:
#>   - assert_eq
class Session
  #[static]
  field opened = 0

  #[static]
  pub def open()
    Session.#opened = (Session.#opened + 1)
    Session()

let session = Session.open()
assert_eq (type session) $Session
```

### Inheritance of Class Members

`class` members are inherited, and `static` members are not. Each class has its
own copy of a class field, initialized from its default:

```
class Derived: Counter

assert_eq $Counter.bump() 2
assert_eq $Derived.count 0
assert_eq $Derived.bump() 1
assert_eq $Counter.count 2
```

### `(call)` as a Class or Static Member

A class or static `(call)` overrides what happens when the class itself is
called. `impl(Type).(call)` may be invoked with a class as its first argument
to obtain the default behavior (creating a new instance and running `(init)`)
in the override. If declared `#[static]`, the override isn't inherited by
subclasses:

```playground
class Shape
  pub field kind = ""

  def (init) self kind
    self.kind = kind

  #[static]
  pub def (call) kind
    echo "building $kind"
    impl(Type).(call) $Shape $kind

class Circle: Shape

Shape "round"     # prints "building round"
Circle "arc"      # no factory: Circle did not inherit it
```

See [Class Objects](../types/classes.md#class-objects) for how the type checker
treats constructing through a class.

## Instance Methods Through `impl`

A class reaches only its class and static members, and then those every type
has. [`impl`](std.impl) gives a class's instance methods instead: each is
unbound, taking the instance as its first argument. It calls a particular
class's implementation, whatever the instance's own class overrides:

```playground
#> import test:
#>   - assert_eq
class Greeter
  pub def greet _self
    "hello"

  #[class]
  pub def greet _cls
    "class hello"

class Loud: Greeter
  pub def greet _self
    "HELLO"

let loud = Loud()
assert_eq $loud.greet() "HELLO"
assert_eq $Greeter.greet() "class hello"
assert_eq (impl(Greeter).greet loud) "hello"
let greet = impl(Greeter).greet
assert_eq (greet loud) "hello"
```

## Operator Overloading

Built-in operators call special methods defined by a class:

```playground
#> import test:
#>   - assert
#>   - assert_eq
class Vec2
  pub field x = 0
  pub field y = 0

  def (init) self x y
    self.x = x
    self.y = y

  def (add) self other
    Vec2 (self.x + other.x) (self.y + other.y)

  def (mul) self scalar
    Vec2 (self.x * scalar) (self.y * scalar)

  def (neg) self
    Vec2 (0 - self.x) (0 - self.y)

  def (eq) self other
    (self.x == other.x && self.y == other.y)

let a = Vec2 1 2
let b = Vec2 3 4
assert_eq (a + b) (Vec2 4 6)
assert_eq (a * 3) (Vec2 3 6)
assert_eq (-a) (Vec2 -1 -2)
assert (a == Vec2 1 2)
```

When the left operand's method is missing or throws
[`UnsupportedError`](std.UnsupportedError) for the right operand, the right
operand's reflected method runs, with the left operand as its argument. For
example, `5 * v` tries `Int`'s `(mul)` and then `v.(rmul) 5`:

| Forward   | Reflected  | Operator |
| --------- | ---------- | -------- |
| `(add)`   | `(radd)`   | `+`      |
| `(sub)`   | `(rsub)`   | `-`      |
| `(mul)`   | `(rmul)`   | `*`      |
| `(div)`   | `(rdiv)`   | `/`      |
| `(ediv)`  | `(rediv)`  | `//`     |
| `(mod)`   | `(rmod)`   | `%`      |
| `(band)`  | `(rband)`  | `&`      |
| `(bor)`   | `(rbor)`   | `|`      |
| `(bxor)`  | `(rbxor)`  | `^`      |
| `(shl)`   | `(rshl)`   | `<<`     |
| `(shr)`   | `(rshr)`   | `>>`     |
| `(eq)`    | `(req)`    | `==`     |
| `(ne)`    | `(rne)`    | `!=`     |

Without a reflected method, `+`, `*`, `&`, `|`, `^`, `==` and `!=` use the
right operand's forward method instead. Without `(ne)`, `!=` negates `(eq)`,
and without `(eq)`, `==` tests strict equality: whether both operands are the
same object, or immediate values of the same type and value.

`impl(Value).(eq)` tests strict equality, ignoring any `(eq)` the operands
define:

```playground
#> import test:
#>   - assert
let a = [1]
assert (a == [1])
assert (impl(Value).(eq) a a)
assert (!impl(Value).(eq)(a, [1]))
```

Defining `(lt)` and `(eq)` is enough for all four comparison operators:

```playground
#> import test:
#>   - assert
class Num
  pub field val = 0

  def (init) self val
    self.val = val

  def (lt) self other
    (self.val < other.val)

  def (eq) self other
    (self.val == other.val)

let n1 = Num 1
let n2 = Num 2
assert (n1 < n2)
assert (n1 <= n2)
assert (n2 > n1)
assert (n2 >= n1)
```

## Special Method Reference

### `(init)`: Constructor

Runs when the class is called, with the new instance as its first argument.
Only a constructor may call an `(init)` directly, to run a parent's with its
own receiver first.

### `(call)`: Function Call

Runs when an instance is called like a function. A class whose instances are
passed where a function is expected lists `Func` among its supertypes. As a
class or static member, `(call)` instead
[replaces calling the class](#call-as-a-class-or-static-member).

```playground
class Multiplier: Func
  field factor = 1

  def (init) self factor
    self.#factor = factor

  def (call) self x
    (x * self.#factor)

let double = Multiplier 2
echo (double 5)   # 10
```

### `(unpack)`: Pattern Unpacking

Returns a value, such as a `Dict`, for patterns to unpack in place of `self`:

```playground
class Point
  field x = 0
  field y = 0

  def (init) self x y
    self.#x = x
    self.#y = y

  def (unpack) self
    {x: self.#x, y: self.#y}

let p = Point 3 4
let :x :y = p
echo "$x, $y"   # 3, 4
```

Without `(unpack)`, unpacking an instance throws
[`ShapelessError`](std.ShapelessError), so a conditional pattern fails to match
it. An `(unpack)` may also throw it explicitly to decline a match.

### `(spread)`: Spreading

Returns a value for `...` to spread in place of `self`:

```playground
#> import test:
#>   - assert_eq
class Options
  pub field verbose = true

  def (spread) self
    {verbose: self.verbose}

def show :verbose = false
  verbose

assert_eq (show(...Options())) true
```

### `(iter)`: Obtain Iterator

Runs when a `for` loop or an iterator method needs an iterator:

```playground
#> import test:
#>   - assert_eq
class NumberRange: Iterable
  field start = 0
  field stop = 0

  def (init) self start stop
    self.#start = start
    self.#stop = stop

  def (iter) self
    (self.#start..self.#stop).iter()

let r = NumberRange 0 5
assert_eq [...r.map(do |n| n * 2)] [0, 2, 4, 6, 8]
```

### `(next)`: Iterator Protocol

Returns an iterator's next value, or throws `IterStop` when it's exhausted:

```playground
#> import test:
#>   - assert_eq
class Counter
  field current = 0
  field stop = 0

  def (init) self start stop
    self.#current = start
    self.#stop = stop

  def (iter) self
    self

  def (next) self
    if (self.#current >= self.#stop)
      throw std.IterStop()
    let value = self.#current
    self.#current = (self.#current + 1)
    value

let seen = []
for n = Counter 0 3
  seen.push $n
assert_eq $seen [0, 1, 2]
```

An iterator type should generally subclass [`Iter`](std.Iter) to inherit its
extra utility methods and an `(iter)` that returns `self`.

### `(sink)`: Obtain Sink

Returns a sink, the opposite of an iterator:

```playground
#> import test:
#>   - assert_eq
class ListCollector
  pub field items

  def (init) self
    self.items = []

  def (sink) self
    self.items.sink()

let collector = ListCollector()
strand.redirect output: $collector do
  put 1
  put 2
  put 3
assert_eq $collector.items [1, 2, 3]
```

### `(put)`: Sink Protocol

Puts a value into a sink:

```
class Summer
  field sum = 0

  def (put) self value
    self.#sum = (self.#sum + value)

  def (sink) self
    self
```

A sink should generally subclass [`Sink`](std.Sink) to inherit its utility
methods and a `(sink)` that returns `self`.

### `(bool)`: Boolean Conversion

Runs when an instance is used as a condition, as in `if`, `while`, `!`, `&&`
and `||`. Without it, instances are always true:

```playground
#> import test:
#>   - assert
#>   - assert_not
class Vec2
  pub field x = 0
  pub field y = 0

  def (init) self x y
    self.x = x
    self.y = y

  def (bool) self
    (self.x != 0 || self.y != 0)

assert_not (bool (Vec2 0 0))
assert (bool (Vec2 1 0))
```

### `(hash)`: Hash Code

Runs for [`std.hash`](std.hash) and when an instance is used as a `Dict` key.
Without it, the hash is based on the instance's identity, matching the default
equality. A class that defines `(eq)` should define `(hash)` too, so that equal
instances hash alike. `std.hash` takes several values and hashes them together:

```playground
#> import test:
#>   - assert_eq
#> import std:
#>   - hash
class Point
  pub field x = 0
  pub field y = 0

  def (init) self x y
    self.x = x
    self.y = y

  def (eq) self other
    (self.x == other.x && self.y == other.y)

  def (hash) self
    hash $self.x $self.y

let d = {}
d[Point 3 4] = "hello"
assert_eq $d[Point 3 4] "hello"
```

### `(str)`: String Conversion

Runs for `str` and string interpolation. Forwards to `(dbg)` by default.

```playground
class Point
  pub field x = 0
  pub field y = 0

  def (init) self x y
    self.x = x
    self.y = y

  def (str) self
    "($(self.x), $(self.y))"

let p = Point 3 4
echo "Point is $p"   # Point is (3, 4)
```

### `(dbg)`: Debug String

Runs for `dbg`:

```playground
#> import test:
#>   - assert_eq
class Node
  pub field val = 0

  def (init) self val
    self.val = val

  def (dbg) self
    "Node($(self.val))"

assert_eq (dbg (Node 1)) "Node(1)"
```

### `(verbatim)`: Verbatim Representation

Runs when an instance is passed to an external program or to `echo`, or is part
of an [implicit concatenation](commands.md#implicit-concatenation). Forwards to
`(str)` by default, but the checker accepts an instance as a program argument,
or in a concatenation, only if its class defines `(verbatim)` (see
[`Verbatim`](std.Verbatim)):

```playground
#> import test:
#>   - assert_eq
class Segments
  pub field parts

  def (init) self *parts
    self.parts = parts

  def (verbatim) self
    "/".join(self.parts)

  def (str) self
    "Segments($("/".join(self.parts)))"

let p = Segments usr local bin
assert_eq (str p) "Segments(usr/local/bin)"
echo $p   # usr/local/bin
```

### `(fmt)`: Formatted Conversion

Runs for a [formatted interpolation](./strings.md#formatted-interpolation),
with a [`FmtSpec`](std.FmtSpec). The spec's `kind` field says which conversion
was asked for, and [`FmtSpec.pad`](std.FmtSpec.pad) applies its fill,
alignment, width and precision to a string:

```playground
#> import test:
#>   - assert_eq
class Field
  pub field name = ""

  def (init) self name
    self.name = name

  def (fmt) self spec
    spec.pad(self.name)

let field = Field "id"
assert_eq "${field:6}" "id    "
```

Without `(fmt)`, an instance still gets width and alignment: the default
converts it with `(verbatim)`, `(str)` or `(dbg)`, according to `kind`, and pads
the result.

A `(fmt)` should throw an error for a spec it doesn't support.

### `(index)` and `(assign)`: Subscript Access

`(index)` runs for `instance[key]` reads, and `(assign)` for
`instance[key] = value` writes:

```playground
#> import test:
#>   - assert_eq
class Table
  pub field data

  def (init) self
    self.data = {}

  def (index) self key
    self.data[key]

  def (assign) self key value
    self.data[key] = value

let t = Table()
t["x"] = 10
assert_eq $t["x"] 10
```

### `(get)` and `(set)`: Dynamic Field Fallback

Run when a field is read or written on an instance that has no member of that
name, with the name as a symbol:

```playground
#> import test:
#>   - assert_eq
class Dynamic
  field data

  def (init) self
    self.#data = {}

  def (get) self key
    self.#data[key]

  def (set) self key value
    self.#data[key] = value

let d = Dynamic()
d.foo = 42
assert_eq $d.foo 42
assert_eq (d.(get) :foo:) 42
```

`x.(get) name` and `x.(set) name value` access a field whose name is computed
at runtime, as `x.name` and `x.name = value` would, members included.
