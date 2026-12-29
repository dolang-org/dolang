# Prelude

The following items are available globally in every Do program without any
`import` statement.

The `dolang` executable layers its
[shell prelude](../shell/index.md#shell-prelude) on top of this core prelude.
Embedded runtimes may provide a different additional prelude.

## `std`

| Name                           | Description                                                 |
| ------------------------------ | ----------------------------------------------------------- |
| [`abstract`](std.abstract)     | Decorator for abstract classes and methods                  |
| [`Array`](std.Array)           | [`Array`](std.Array) type                                   |
| [`array`](std.array)           | Variadic array factory                                      |
| [`Bin`](std.Bin)               | [`Bin`](std.Bin) type                                       |
| [`BinBuf`](std.BinBuf)         | Mutable byte buffer                                         |
| [`Bool`](std.Bool)             | [`Bool`](std.Bool) type                                     |
| [`bool`](std.bool)             | Truthiness coercion                                         |
| [`class`](std.class)           | Inherited class member decorator                            |
| [`dbg`](std.dbg)               | Debug representation                                        |
| [`Dict`](std.Dict)             | [`Dict`](std.Dict) type                                     |
| [`dict`](std.dict)             | Dictionary factory from key arguments                       |
| [`discard`](std.discard)       | Evaluates arguments and returns `nil`                       |
| [`exhaustive`](std.exhaustive) | Decorator making a class's direct subclasses its only kinds |
| [`fields`](std.fields)         | Proxy for a value's public fields                           |
| [`final`](std.final)           | Decorator forbidding subclasses                             |
| [`Float`](std.Float)           | [`Float`](std.Float) type                                   |
| [`float`](std.float)           | Numeric coercion and parsing                                |
| [`Func`](std.Func)             | [`Func`](std.Func) type                                     |
| [`getter`](std.getter)         | Class field getter decorator                                |
| [`Int`](std.Int)               | [`Int`](std.Int) type                                       |
| [`int`](std.int)               | Integer coercion and parsing                                |
| [`Iter`](std.Iter)             | Iterator type                                               |
| [`Iterable`](std.Iterable)     | Iterable value type                                         |
| [`mixable`](std.mixable)       | Decorator allowing combination with unrelated classes       |
| [`Pack`](std.Pack)             | [`Pack`](std.Pack) type                                     |
| [`pack`](std.pack)             | Variadic `Pack` factory                                     |
| [`Range`](std.Range)           | [`Range`](std.Range) type                                   |
| [`Record`](std.Record)         | [`Record`](std.Record) type                                 |
| [`record`](std.record)         | Variadic `Record` factory                                   |
| [`Set`](std.Set)               | [`Set`](std.Set) type                                       |
| [`setter`](std.setter)         | Class field setter decorator                                |
| [`Sink`](std.Sink)             | Sink type                                                   |
| [`Sinkable`](std.Sinkable)     | Type of values that provide sinks                           |
| [`static`](std.static)         | Uninherited class member decorator                          |
| [`Str`](std.Str)               | [`Str`](std.Str) type                                       |
| [`str`](std.str)               | Textual representation                                      |
| [`StrBuf`](std.StrBuf)         | Mutable string buffer                                       |
| [`Struct`](std.Struct)         | [`Struct`](std.Struct) type                                 |
| [`struct`](std.struct)         | Variadic struct factory                                     |
| [`Sym`](std.Sym)               | [`Sym`](std.Sym) type                                       |
| [`sym`](std.sym)               | Symbol interning                                            |
| [`Tuple`](std.Tuple)           | [`Tuple`](std.Tuple) type                                   |
| [`tuple`](std.tuple)           | Variadic tuple factory                                      |
| [`Type`](std.Type)             | [`Type`](std.Type) type                                     |
| [`type`](std.type)             | Type query and test function                                |
| [`unsealed`](std.unsealed)     | Decorator letting other modules inherit from a class        |
| [`Value`](std.Value)           | Supertype of all values                                     |

## Checker-only names from `std`

These names are available in annotations without an import. They do not bind
runtime values, including [`BaseArray`](std.BaseArray),
[`BaseDict`](std.BaseDict) and [`BaseRecord`](std.BaseRecord), which are
runtime classes. Use a qualified name or
an explicit runtime import to use those classes as values.

| Names                                                                                                                          | Purpose                                             |
| ------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------- |
| [`Never`](std.Never), [`Union`](std.Union)                                                                                     | Empty type and unions, including expanded schemas   |
| [`Seq`](std.Seq), [`AssignSeq`](std.AssignSeq), [`MutSeq`](std.MutSeq)                                                         | Sequences and their mutation capabilities           |
| [`Map`](std.Map), [`AssignMap`](std.AssignMap), [`MutMap`](std.MutMap)                                                         | Keyed reads, assignment, and removal                |
| [`Mixed`](std.Mixed), [`AssignMixed`](std.AssignMixed), [`MutMixed`](std.MutMixed)                                             | Positional and keyed reads, assignment, and removal |
| [`Index`](std.Index), [`Assign`](std.Assign), [`Spread`](std.Spread), [`Unpack`](std.Unpack)                                   | Indexing, assignment, spreading, and destructuring  |
| [`BaseIterable`](std.BaseIterable), [`BaseIter`](std.BaseIter), [`BaseSinkable`](std.BaseSinkable), [`BaseSink`](std.BaseSink) | Minimal iteration and sink protocols                |
| [`UnpackIter`](std.UnpackIter), [`UnpackIterable`](std.UnpackIterable)                                                         | Iteration with read-only unpacking                  |
| [`Verbatim`](std.Verbatim)                                                                                                     | Conversion to a program argument                    |
| [`SeqRest`](std.SeqRest), [`MixedRest`](std.MixedRest)                                                                         | Pattern rests of values and of entries              |
| [`BaseArray`](std.BaseArray), [`BaseDict`](std.BaseDict), [`BaseRecord`](std.BaseRecord)                                       | Native container read-only interfaces               |

## `strand`

The module itself is imported, along with these functions:

| Name                          | Description                         |
| ----------------------------- | ----------------------------------- |
| [`fork`](strand.fork)         | Executes blocks concurrently        |
| [`pipeline`](strand.pipeline) | Connects concurrent pipeline stages |
| [`stream`](strand.stream)     | Creates a background stream strand  |
| [`put`](strand.put)           | Writes to the strand-local output   |
| [`spawn`](strand.spawn)       | Creates a background strand         |
