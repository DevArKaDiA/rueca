# How Rueca works: building the graph and answering with it

This document explains the method: what Rueca extracts from source code, how
it turns that into a graph, what the graph contains, and exactly which parts
of it each tool reads. It describes the alpha as implemented.

The *why* lives in the [RFCs](rfcs/) and the [decisions log](decisions.md);
the exact tool arguments and result shapes live in [tools.md](tools.md);
byte-level formats live in the crate docs (`rueca-segment`).

Structured data (config keys, env vars, the code ↔ config bridge) and the
extension to Go, C/C++ and Java are designed in [RFC
0003](rfcs/0003-structured-data-and-languages.md); this document changes as
each part lands. Structured data and the bridge are implemented (§4.2–§4.4,
§5); Go, Java, C# and C/C++ are built on the shared resolver rules.

Contents:

1. [The pipeline in one picture](#1-the-pipeline-in-one-picture)
2. [Vocabulary](#2-vocabulary)
3. [A worked example](#3-a-worked-example)
4. [Building the graph](#4-building-the-graph)
5. [The graph schema](#5-the-graph-schema)
6. [How each tool uses the graph](#6-how-each-tool-uses-the-graph)
7. [Confidence: how to read an edge](#7-confidence-how-to-read-an-edge)
8. [Determinism, incrementality, limits](#8-determinism-incrementality-limits)
9. [Where the code lives](#9-where-the-code-lives)
10. [Embeddings (RFC 0007)](#10-embeddings-rfc-0007)

---

## 1. The pipeline in one picture

```text
                 per file (parallel, cached by blob)              per snapshot                   query time
              ┌──────────────────────────────────────┐   ┌──────────────────────────┐   ┌─────────────────────────┐
working tree ─┤ walk → read → blob SHA → tree-sitter ├──▶│ resolve: facts → graph   ├──▶│ segment (one file)      │◀── the tools
              │        → FileFacts                   │   │ nodes + edges + evidence │   │ + content packs (zstd)  │
              └──────────────────────────────────────┘   └──────────────────────────┘   └─────────────────────────┘
                 rueca-index + rueca-lang-*                 rueca-resolve                   rueca-segment, rueca-query
```

Two ideas carry the whole design:

- **Extraction is local, resolution is global.** A language pack looks at
  *one file* and reports what it sees (definitions, references by name,
  imports by specifier). It never guesses what a name points to. Linking
  names across files happens once, in the resolver, with the whole snapshot
  in view. This is what makes per-file caching possible and keeps every
  guess in one place.
- **Every edge says how it was made.** Edges carry a *strategy* and a
  *confidence*. The graph does not pretend to be a compiler; it tells the
  agent which links are certain and which are educated guesses.

## 2. Vocabulary

| Term | Meaning |
|---|---|
| **Snapshot** | One indexed state of a working tree: repo id, commit (or `worktree`), dirty flag. |
| **Blob** | A file's content, identified by its git blob SHA-1. The unit of caching and content storage. |
| **Facts** (`FileFacts`) | What one file says about itself: definitions, references, imports, parse errors, line count. Output of a language pack. |
| **Definition** | A named thing declared in a file (class, function, method, field, variable, constant, interface, type alias, enum, test…), with its span, signature, docstring and parent. |
| **Reference** | A use of a name: a call, `new`, type annotation, decorator, `raise`/`throw`, read or write. Has a name, an optional receiver (`self`, `app`, `a.b`) and the definition that encloses it. |
| **Import** | A module specifier plus imported names (`from .http import Session`). |
| **Module name** | How other files refer to a file: Python `shop.http`; ECMAScript `src/util/index` (path without extension); Markdown and data files `docs/guide.md` (path with extension); Go the package import path; Java the package; C# the namespace. PHP and C/C++ files have none: code refers to classes and functions by namespace, never to files. |
| **Qualified name** | Global name of a definition: module name + separator + local name. Python `shop.http.Session.send`; ECMAScript `src/util/index:formatAmount`; Markdown `docs/guide.md:Install > Linux`; PHP the fully qualified name, members after `::` (`App\Models\User::save`); data `config/app.yaml:database.host` (the local name is a **key path**); Go `github.com/gin-gonic/gin.Engine.ServeHTTP`; Java `com.example.Owner.getPets`; C# `Acme.Shop.Store.Add`; C/C++ `fmt::v11::format_to`. |
| **Package** | Files that share one module namespace without imports: Go and Java packages and C# namespaces (same module name), Terraform modules (same directory). Declared by the pack (`module_scope`). |
| **Canonical env var** | One file-less `EnvVar` node per environment variable name (`$env:DATABASE_URL`): code that reads it has a `READS` edge to it, manifests that set it a `WRITES` edge. |
| **Node / edge** | The resolved graph. Nodes are definitions plus `Repository` / `Folder` / `File`; edges are typed relations between them. |
| **Strategy / confidence** | How a reference edge was resolved, and how much to trust it (0–1). |
| **Segment** | The immutable file that stores one snapshot's graph and indexes. |
| **Content pack** | Compressed file contents, keyed by blob SHA, shared across segments. |
| **Symbol id** | Stable, human-readable id: `repo@commit:path#Local.name`, e.g. `local/shop@worktree:shop/http.py#Session.send`. |

## 3. A worked example

A three-file Python package, `shop/`:

```python
# shop/__init__.py   (empty)

# shop/http.py
class Session:
    """HTTP session with connection reuse."""

    def request(self, method, url):
        return self.send(method)

    def send(self, req):
        return req

# shop/api.py
from .http import Session


def get(url):
    return Session().request("GET", url)
```

`rueca index` produces **9 nodes and 12 edges** (actual output):

```text
Repository local/shop
└─CONTAINS─ Folder shop
   ├─CONTAINS─ File shop/__init__.py
   ├─CONTAINS─ File shop/http.py ─DEFINES─ Class Session ─DEFINES─┬─ Method request
   │                                                               └─ Method send
   └─CONTAINS─ File shop/api.py  ─DEFINES─ Function get
                                 ─IMPORTS─▶ File shop/http.py

Method request ─CALLS─▶ Method send     0.90  type_resolved   (self.send → member of the enclosing class)
Function get   ─CALLS─▶ Class Session   0.95  import_resolved (Session bound by `from .http import Session`)
Function get   ─CALLS─▶ Method request  0.85  type_resolved   (receiver `Session()` constructs a `Session`)
```

The last edge is the interesting one. A human sees that `Session()` returns a
`Session`, so `.request` is `Session.request`. The pack sees it too: calling
a class-like name constructs an instance, so it reports the receiver as
`$type:Session` (§4.2), and the resolver finds `request` in that class
(strategy 5, 0.85). Without that evidence — `make().request()` with `make`
defined in another file — the resolver would fall back to "the only method
called `request` in the project" and mark the edge 0.5 / `heuristic`; an
agent that needs certainty can ask `trace` with `min_confidence: 0.6` and
such edges disappear. The sections below reference this example.

## 4. Building the graph

### 4.1 Walk and snapshot identity (`rueca-index`)

1. Walk the root with the `ignore` crate: `.gitignore`, `.ignore`, global git
   excludes, plus hard excludes for dependency, build and cache directories
   (`node_modules`, `.venv`, `dist`, `__pycache__`, …), minified bundles,
   source maps and lockfiles. Hidden files are kept (`.github/` matters).
2. Read each file **once**, compute its git blob SHA. Files over 2 MiB or
   binary are listed but not extracted. Every listed file gets a `File` node
   and is content-searchable if it is text, even without a language pack.
3. Identity from git via `gix`: repo id from `remote.origin.url`
   (`github.com/owner/name`) or `local/<dir>`; commit = `HEAD`; *dirty* when
   any indexed blob differs from the `HEAD` tree.

### 4.2 Extract facts per file (`rueca-lang-python`, `rueca-lang-typescript`, `rueca-lang-php`, `rueca-lang-go`, `rueca-lang-java`, `rueca-lang-cpp`, `rueca-lang-rust`, `rueca-lang-shell`, `rueca-lang-csharp`, `rueca-lang-kotlin`, `rueca-lang-ruby`, `rueca-lang-sql`, `rueca-lang-swift`, `rueca-lang-markdown`, `rueca-lang-data`, `rueca-lang-proto`)

Each supported code file is parsed with tree-sitter under a budget (size, time,
depth). The pack walks the syntax tree and emits facts. In the example,
`shop/http.py` yields:

```text
definitions:
  0 Class    Session           parent: —   span 1–8  signature "class Session"  doc "HTTP session…"
  1 Method   Session.request   parent: 0   span 4–5  signature "def request(self, method, url)"
  2 Method   Session.send      parent: 0   span 7–8  signature "def send(self, req)"
references:
  Call  name "send"  receiver "self"  enclosing: 1 (Session.request)   line 5
```

and `shop/api.py` yields the import `from .http import Session` (level 1),
the function `get`, and two calls inside it: `Session` (no receiver) and
`request` (receiver `$type:Session`, see *receiver types* below).

What packs deliberately do and don't do:

- **Containment and local qualified names** (`Session.request`) come from the
  nesting of definitions. The parent link becomes a `DEFINES` edge later.
- **Local variables are filtered at the source.** `url`, `method` and `req`
  are parameters, so reads of them are not reported. The decision "is this
  identifier local?" is driven by vendored tree-sitter `locals.scm` queries
  (adapted from nvim-treesitter and bloop, see `NOTICE`), plus the scope rules
  queries cannot express (Python closures, `global`/`nonlocal`, class-body
  scope; JS hoisting). This removes most noise before resolution.
- **No cross-file knowledge.** `Session` in `api.py` is just a name with no
  receiver. The pack does not know it is a class.
- **PHP names are qualified at extraction.** PHP resolves every class,
  function and constant name at compile time from two things in the file
  itself: the current `namespace` and its `use` imports.

  The PHP pack applies those rules, so `new User` under `use
  App\Models\User` is reported as the name `User` in namespace
  `\App\Models\`, `strlen()` inside `namespace App` as "`App\strlen`, else
  global `strlen`", and `User::find()` as member `find` of class
  `\App\Models\User`. This is still one-file knowledge; which file defines
  `App\Models\User` is the resolver's job.

  The pack also types receivers from declarations in the same file: `$user`
  in `$user->save()` holds a `User` when every binding of `$user` in its
  scope says so (typed parameter, `catch (User $e)`, `$user = new User`,
  docblock `@param User $user`), and `$this->repo` has the declared type of
  property `$repo` (typed, promoted or `@var`). Variable scopes come from a
  vendored `locals.scm`; variables themselves are never references.
- **Go receivers are typed from the file's declarations.** A Go method is
  declared outside its type (`func (s *Server) Start()`, possibly in another
  file of the package), so the pack names it `Server.Start` at top level and
  rewrites its receiver variable to the reserved `$self`.

  Calls on other variables carry what the file declares about them as `$type:T`:

  - A typed parameter (`c *gin.Context`, also in function literals),
  - `var x T`,
  - `x := T{}` / `&T{}` / `new(T)`,
  - The named result of a function of the same file,
  - The constructor convention `x := NewT()` (a heuristic),
  - A type assertion,
  - A type-switch `case`,
  - A struct field of a type declared in the file (`s.store.Get()` with
    `store *store.Store`).

  Chains that reach a package-qualified type (`c.Request.Header.Set()` with
  `Request *http.Request`) are written relative to that type, so a
  third-party type makes the call external rather than a name guess. Type
  parameters are scoped by the locals query and never become references.
- **Java receivers are typed from declarations.** Parameters, locals (`var x
  = new T()` included), pattern variables, `catch` parameters and fields of
  the enclosing classes are declared with a type, so `x.m()` is reported
  with the receiver `$type:T` (§4.4, typed receiver), written as in the
  source; a bounded type parameter (`F extends Figure`) stands for its
  bound, and a call on the result of a method of the file's own types
  (`getAsSingleElement().getAsBoolean()`) for its declared return type.

  Locals come from a vendored `locals.scm` and are never references.
  Overloaded methods and constructors get a parameter suffix in their
  qualified name (`Parser.parse(String)`, `Parser.parse(String,int)`; a
  method that is not overloaded stays bare), calls carry their argument
  count and, in the name, the static types of the arguments the file knows
  (`value$args:long`: literals, typed locals, parameters and fields, `new
  T()`, casts), and constructors are members named like their class.

  Anonymous classes (`new TypeAdapter<Foo>() {…}`) and enum constant bodies
  are classes named after their base (`TypeAdapter$1`, children of the
  enclosing definition), so their methods are definitions with their own
  callers and `OVERRIDES`. Fully qualified type names (`com.acme.Owner`) and
  static on-demand imports are recorded as extra single imports so they
  resolve like explicit ones.
- **Shell functions are file-level, whatever their nesting.** A shell (sh,
  bash; zsh and ksh read with the bash grammar, best effort) function is
  global once its definition runs, so `f() {…}`, `function f {…}` and a
  function defined inside another function or an `if` are all `Function`
  definitions named `f` at file level (two definitions of one name in a file
  are one node, the first). The module name is the path
  (`scripts/deploy.sh:deploy`).

  File-level assignments are `Variable`s (`readonly` / `declare -r`:
  `Constant`), and `export NAME=…`, `declare -x NAME`, `local -x` and a
  command's `NAME=value cmd` prefix are `EnvVar` providers (children of the
  enclosing function, values never shown).

  - Calls are command words that are literal names, wherever the command
    sits (pipelines, `&&` / `||` lists, subshells, `$(…)`, `<(…)`,
    conditions, `time` / `!`, `eval 'literal'`);
  - `command f`, `exec f`, `xargs f`, `sudo f` never run a shell function
    and give nothing;
  - A `trap` handler names a callback (a `Read`, so a `REFERENCES` edge, not
    `CALLS`);
  - A command word that is a path or a script name (`./deploy.sh`, `bash
    scripts/x.sh`, `"$DIR/x.sh"`) is a `Call` with the `$script` receiver,
    which the resolver links to the script's `File` node.
- **One shell dialect per file, a grammar per dialect.** The pack decides
  `sh`, `bash`, `zsh`, `ksh` or `bats` from the path and the bytes alone
  (the `.bats` extension, a ShellCheck `shell=` directive, the `#!` line,
  zsh's `#compdef` / `#autoload`, the file name, an editor modeline, a
  directory named after a shell, content signals, else `sh`) and writes it
  at the end of every function signature (`deploy() # bash`).

  zsh files are parsed with tree-sitter-zsh, the others with
  tree-sitter-bash; when the dialect's grammar leaves errors and the other
  one reads the whole file without any, that tree is extracted.

  A few constructs a grammar rejects although the shell accepts them are
  rewritten before parsing with same-length text (spans stay exact;
  signatures and docs quote the file as written):

  - For the bash grammar `${s:$i:1}`, `&` / `<` / `>` / `;` in an
    expansion's pattern, a line-start `\.` (nvm's alias bypass), zsh
    parameter flags, a here-string after an output redirection;
  - For the zsh grammar `$$` before more text, the arguments of an anonymous
    function, commented-out assignments and unquoted `%{` prompt escapes;
  - For both `for x do`, `0x$h` in arithmetic and `} 0<file`.

  What a grammar still cannot read stays an ERROR node, counted as a parse
  error.
- **C# names follow the namespace.** The module name of a file is the
  namespace its types share (block `namespace A.B { … }`, nested blocks or
  file-scoped `namespace A.B;`), so the global name of a method is
  `Acme.Shop.Store.Add`; files of one namespace are one package wherever
  they live (§4.3).

  Classes and records are `Class`, structs and record structs `Struct`,
  interfaces `Interface`, enums `Enum` (members `Constant`s), delegates
  `TypeAlias`; methods, constructors (named like their type), destructors,
  operators and explicit interface implementations (`Store.IStore.Run`) are
  `Method`s, local functions `Function`s under their method, fields,
  properties, events, indexers and record parameters `Field`s, `const`
  fields `Constant`s.

  Receivers are typed from declarations as in Java (parameters, locals, `var
  x = new T()`, casts, `as`, patterns, `out` declarations, `foreach` and
  `catch` variables, primary-constructor parameters, fields and properties
  of the enclosing types; a constrained type parameter stands for its first
  class constraint), and a call on the result of a call the file cannot type
  is `$ret:<receiver>#<name>` (`?` when awaited), which the resolver types
  from the callee's declared return type (`Task<T>` awaited is `T`).

  Overloads get Java's parameter suffix (`Add(Item)`, `Add(string,int)`,
  `params object[]` written `object...`), calls carry their arity and
  argument types. A file whose `#if` blocks split a declaration is read in
  its first-branch configuration when that parses better.
- **Kotlin names follow Java's.** The module name is the `package`; local
  names join containers with `.` (`Order.Companion.create`, `main.local`),
  constructors (primary, secondary and the implicit one of a class without
  parameters) are members named like their class, and overloads get a
  parameter suffix (`Order(Long,Int)`; `vararg` as `T...`).

  A top-level extension function is named after its receiver type
  (`String.shout`), which makes an extension of a project type of the same
  package one of its members for the resolver; same-named top-level
  functions of a file get suffixes too.

  `object`s and companion objects are `Class`es (a companion
  `Order.Companion` unless named), `val` / `var` constructor parameters are
  properties (`Field`), anonymous objects are classes named after their base
  (`Runnable$1`). The primary constructor spans the class header, where the
  calls of the supertype list and default arguments are written; `init`
  blocks belong to the class.
- **Swift names carry their selector.** The module name is the SwiftPM
  target (§4.3); local names join types and members with `.` and every
  callable but `deinit` ends with its argument labels, Swift's own full name
  (`Point.draw(at:_:)`, `Point.init(x:y:)`, `Point.subscript(_:)`,
  `parse()`), so `init(x:)` and `init(y:)` are two overloads; callables of
  one scope that share labels and differ by type add their parameter types
  after a `|` (`element(named:nodes:|String,[Node])`).

  Members of `extension T` are top-level definitions named `T.m`, so the
  resolver makes them members of `T` wherever `T` is declared — another file
  of the target, or another target of the snapshot.

  Structs, enums (cases are `Constant`s), classes and actors, protocols
  (`Interface`, their requirements are its members), `init` / `deinit` /
  `subscript` / operators (`Method`s named by keyword or operator),
  properties (`Field`) and `typealias` / `associatedtype` (`TypeAlias`).

  Property accessors and closures are not definitions: their calls belong to
  the property or to the function that writes the closure.
- **Rust names follow the module tree, items join with `.`.** The module
  name of a file is its module path, crate name first (`rueca_index::link`,
  from `Cargo.toml` and the file layout, §4.3); the local name of an item
  joins its containers with `.`: a function `f`, a nested function
  `outer.inner`, an item of an inline module `m.f` (the module is a `Module`
  definition owning its items), a trait item `Tr.m`.

  Items of an `impl` block are named after the last segment of the self type
  (`impl<T> Vec<T>` → `Vec.push`, `impl Display for &Foo<'a>` → `Foo.fmt`)
  and are top level (or children of their inline module), not children of
  the type: the block may be in another file than the type. They carry the
  self type as written in `bases` and the trait in `implements`, which the
  resolver turns into membership, `IMPLEMENTS` and `OVERRIDES` (§4.4).

  Structs and unions are `Struct` (named fields are `Field`s), enums `Enum`
  (variants `Constant`s), traits `Interface`, `macro_rules!` a callable
  `Function` (an invocation of a repository macro is a call).

  Receivers are typed from the file (`self` → `$self`, annotations, `T { …
  }` / `T::new()` / `T(…)`, return types of the file's functions and
  methods, `?` / `unwrap()`, `for` elements, `Some(x)` patterns, struct
  fields, a generic parameter's bound, `impl Tr` / `dyn Tr`, smart pointers
  seen through); `self.a.b.m()` with `a` declared in another file is
  `$member:a.b`, and the result of a call the file cannot type (a function
  or method of another file) is `$ret:<receiver>#<name>` (`?` when
  unwrapped), which the resolver types from the callee's signature.

  **Macro arguments are code**: a macro's argument list is a flat token tree
  to tree-sitter, so the pack parses it again on its own — wrapped as a
  tuple, an array or a block, the text copied byte for byte so every node
  maps back to the file by one offset — and visits it like the file's own
  code (`println!("{}", total())`, `assert_eq!(v.len(), 3)`, `vec![make()]`,
  `write!(f, …)`), with its own local scopes for closures inside the
  arguments.

  Standard macros are not references; `stringify!`, `concat!`, `include*!`
  and `quote!`-style token builders are not re-parsed, and `macro_rules!`
  bodies are token patterns, not code (rust-analyzer records no references
  in them either).

  **Macro bodies that are items are items**: crates gate groups of items
  behind pass-through macros (tokio's `cfg_net! { pub mod tcp; pub use
  tcp::listener::TcpListener; }`, `cfg_if! { if #[cfg(unix)] { … } else { …
  } }`), so an invocation in item or statement position whose body parses on
  its own as items (every branch of a `cfg_if!`-shaped body) is opened in
  place before the walk:

  - A same-length rewrite blanks its delimiters and leaves `name!{}`, so its
    definitions, `use` and `mod` declarations are those of the enclosing
    file, inline module or function at their real positions,
  - The invocation is still a call of the macro.

  Rounds repeat for nested macros; a round that adds parse errors is
  dropped.

  **Attribute macros are decorators**: an attribute that is not built in
  (`#[tokio::main]`, `#[tracing::instrument]`, `#[rstest]`; not `#[derive]`,
  `#[cfg]`, `#[test]`, tool attributes or derive helpers such as
  `#[serde(…)]`) is a `Decorator` reference of the item, which the resolver
  turns into `DECORATES` from the `#[proc_macro_attribute]` function to the
  item, also across repositories.
- **Ruby names are constant paths.** Ruby constants are global and classes
  open, so a Ruby file has no module name and a definition is named by its
  constant path:
  - The enclosing `module` / `class` bodies joined with their compact paths
    (`module A; class B::C` → `A::B::C`, `class ::D` → `D`),
  - Instance methods after `#` (`A::B#m`),
  - Singleton methods after `.` (`def self.m`, a `def` inside `class <<
    self`, a `module_function` method: `A::B.m`),
  - Top-level `def`s by name (`Function`).

  A class reopened in another file is another node with the same name.
  Accessors (`attr_reader :a`) are `Field`s, `alias` / `alias_method` and a
  literal `define_method(:m)` are methods, `X = Struct.new(…) do … end` is a
  class. Superclasses and mixins are `bases` (`Base`, `include:M`,
  `extend:M`, `prepend:M`).

  A bare identifier is a call with an implicit `self` unless the vendored
  `locals.scm` says it is a local variable (assigned earlier in its `def`,
  or a parameter).

  Receivers are written for the resolver: `self`, `self.class`, constant
  paths, `$type:Foo` for a variable every assignment of which builds `Foo`
  (`Foo.new`), a Sorbet `sig`, an RBS comment (`#: (Foo a) -> Bar`) or
  `T.let`, `$ret:<receiver>#<name>` for the result of a call, and `$super`;
  a declared return type is kept in the signature after ` #: -> ` for the
  resolver (§4.4).
- **Receiver types from declarations and assignments** (TS/JS, Python;
  "strategy 5"). A per-file pre-pass records what every binding of a name
  says about its type, per function (and for module-level names and class
  fields): an annotation (`c: Context`, `let x: Foo = …`, `opt?: Foo |
  undefined`, Python `req: Request`, `Optional[Foo]`, `"Foo"`), or a value
  that constructs one (`new T()`, `v as T`, `<T>v`; Python `x = Foo(…)`, or
  a call of a function or method of the same file with a return annotation,
  `ctx = self.request_context(env)`).

  A name is typed when its annotations agree, or, without one, when every
  binding and assignment of it constructs the same type; anything else — a
  reassignment to another or an unknown value, destructuring, `for` /
  `catch` / `with` targets, a parameter without annotation — leaves it
  untyped.

  Class fields work the same way (`#node: Node`, `private cache = new
  Cache()`, TS parameter properties, `this.x = new T()`; Python `self.x =
  Foo()`, class-body annotations), and so do module-level bindings used in
  functions (`const app = new Hono(); … app.get()`).

  TS/JS also types a name by the bound of its type parameter (`d: D` with `D
  extends Dog`), the element of an annotated array for an array-method
  callback parameter and a `for … of` variable (`xs: T[]; xs.map((x) =>
  x.m())`), and a call of a module-level function or of a method of the
  file's classes by its declared return type (`b.map(f).get()`,
  `Registry.create().m()`); a function whose every `return` is an object
  literal types its result as itself, its object-literal methods being its
  members (`const c = makeCounter(); c.next()`).

  The call is then reported with the receiver `$type:T`. Types are
  file-local: a callback parameter typed only by context (`app.use((c, next)
  => …)`) or a value returned by a function of another file stays untyped.
  PHP does the same from its own declarations (`(new Foo())->m()`, inline
  `/** @var Foo $x */` included).
- **C and C++ names carry their namespace and class path**
  (`geo::Circle::area`), like PHP's: code never refers to files, so the
  module name is empty. Prototypes and in-class method declarations are
  definitions marked `is_declaration`; an out-of-line body (`double
  Circle::area() const {…}` inside `namespace geo`) is a top-level `Method`
  with the same qualified name, which is how the resolver pairs the two.

  When a file declares several callables with one name and different
  parameters, all of them get the parameter types as a suffix
  (`geo::scale(double)`, `geo::scale(double, double)`); callables with the
  same parameters are told apart by a comment the lookups ignore: their
  qualifiers (`get()` and `get(/*const*/)`) or, for another body (a SFINAE
  overload, one body per `#if` branch), its ordinal (`write(OutputIt,
  T/*#2*/)`).

  A function template's explicit specialization is named with its arguments
  (`num_bits<int128_opt>`), so calls bind the primary template.

  Macros are definitions (`#define GEO_PI 3.14` → `Constant`, `#define
  GEO_SQ(x) …` → `Function`), and their invocations are **uses** (`Read`, so
  `REFERENCES` edges), not calls; the calls a macro's body makes (read
  lexically: `#define lua_pop(L,n) lua_settop(L, -(n)-1)`) are calls of the
  macro's definition, which the resolver passes on to every user of the
  macro (*macro expansion* below), as the code after preprocessing does.

  C++ calls carry the static types of literal, cast and local-variable
  arguments (`Write$args:char`) for overload choice. A class template
  specialization is its own class, named with its arguments
  (`formatter<std::error_code>`).

  There is no C preprocessor; the pack prepares the text the grammar parses
  with **same-length rewrites** (offsets, lines and the text read for names
  stay the original's):

  - Macro tokens whose position allows no other reading are blanked
    (`FMT_API`, `FMT_ENABLE_IF(…)` in a template head);
  - An `#if` group keeps all its branches when the grammar can take them
    together and otherwise collapses to one branch, as a preprocessor with
    one configuration would (a function header written once per branch, a
    group inside an expression), with Objective-C and C++/CLI branches
    dropped (no grammar parses them);
  - Test heads become blocks (`TEST(Suite, Name) {` in C, Catch2 / doctest
    `TEST_CASE("title") {` in C++, as `if (…)`);
  - At each remaining parse error a targeted repair is tried (`va_arg(ap,
    char*)`, a loop macro before a block, a statement macro without `;`, an
    unknown specifier macro such as `static redisAtomic size_t n`, …), kept
    only when the file's error count drops (`rueca-lang-cpp` crate docs,
    *Macros and conditional compilation*).

  A namespace macro (`FMT_BEGIN_NAMESPACE` … `FMT_END_NAMESPACE`) leaves the
  segment `${FMT_BEGIN_NAMESPACE}` in the qualified names inside, which the
  resolver expands from the macro's definition anywhere in the snapshot
  (`fmt::v12::format_to`).

  Receivers are typed from declarations in the file: `obj.m()` / `p->m()` is
  reported with the receiver `$type:Foo` when `obj` is a parameter, local,
  field of the enclosing class or global declared `Foo`, `Foo*`, `const
  Foo&`, or `auto obj = new Foo`, or the result of a callable of the file
  declared to return `Foo` (`Conn::open()->close()`).

  A member chain whose type the file does not know (`member_.m()` in an
  out-of-line body whose class is declared in a header) is
  `$member:member_`, typed by the resolver; a namespace-qualified name
  `ns::f()` is `$ns:ns`.
- **Tests are definitions too**:
  - `test_*` functions and `Test*` classes in Python;
  - `describe` / `it` / `test` blocks in JS/TS and Pest become `Test` nodes
    whose qualified name is the describe chain;
  - PHPUnit `test*`, `@test` and `#[Test]` methods of `*Test` / `*TestCase`
    subclasses are tests;
  - Go `Test…`, `Benchmark…`, `Fuzz…` and `Example…` functions of `_test.go`
    files are tests;
  - In Java, JUnit 4 / 5 and TestNG `@Test` (and parameterized, repeated,
    factory) methods, their fixture methods, JUnit 3 `test*` methods, and
    classes named `*Test` / `*Tests` / `*IT` or declaring tests (`Method` /
    `Class` with `is_test: true`);
  - GoogleTest `TEST(Suite, Name)` / `TEST_F` / `TEST_P` (`Suite::Name`) and
    Catch2 / doctest `TEST_CASE("title")` blocks;
  - In Rust, functions with a test attribute (`#[test]`, `#[tokio::test]`,
    `#[bench]`, `#[rstest]`, …), everything in a `#[cfg(test)]` module and
    every definition under `tests/` or `benches/`;
  - In shell, bats `@test "name" { … }` blocks (`Test` definitions; the
    grammar reads them as commands, the pack rebuilds the blocks), every
    definition of a test file (test directories, `*.bats`, `test_*.sh`,
    `*_test.sh`, `*_spec.sh`) and, in a file that sources shunit2, its
    `test*` functions and hooks;
  - In C#, xUnit `[Fact]` / `[Theory]`, NUnit `[Test]` / `[TestCase]` /
    `[TestCaseSource]` and MSTest `[TestMethod]` / `[DataTestMethod]`
    methods, fixture methods of test classes, classes with `[TestClass]` /
    `[TestFixture]` or a test, and every definition of a test project
    (`Foo.Tests/`, `Foo.UnitTests/`, …) or under `test/` / `tests/`;
  - In Kotlin, `@Test` functions (JUnit 4 / 5, kotlin.test, TestNG),
    fixtures of test classes, and classes named `*Test` / `*Tests` / `*Spec`
    / `*IT`, annotated `@Nested` / `@RunWith` / `@ExtendWith`, extending a
    Kotest spec or declaring tests;
  - In Swift, classes inheriting `XCTestCase` (or Quick's `QuickSpec` /
    `AsyncSpec`), types annotated `@Suite` and `*Tests` types declaring
    `@Test` functions, with their members, and `@Test` functions (Swift
    Testing).
- **Named function expressions are definitions** in JS/TS wherever they
  appear (`app.use(function handler() {})`, `defineGetter(req, "query",
  function query() {})`, `return function timing() {}`): a `Function` child
  of the enclosing definition. Anonymous callbacks are not.
- **Exports the resolver needs exactly are recorded as facts**: in JS/TS,
  `export default x`, `module.exports = x` and `export { a as b }` become
  re-exports of the file's own names, so `import x from "./m"` binds the
  right definition instead of a guess.

**Documents** (`.md`, `.markdown`) are parsed with the pure-Rust
[`pulldown-cmark`](https://github.com/pulldown-cmark/pulldown-cmark) instead
of tree-sitter, and become structure in the same graph:

- Every top-level heading (ATX or setext) is a `Section` definition whose
  parent is the nearest preceding heading of a lower level, so `DEFINES`
  gives the document tree (`# Install` contains `## Linux`). The local
  qualified name is the heading chain joined by ` > ` (`Install > Linux`);
  a repeated chain gets a ` (2)`, ` (3)`, … suffix. The span runs from the
  heading to the last non-blank line before the next heading of the same or
  a higher level, the signature is the heading line (`## Linux`) and the doc
  is the section's first prose paragraph (badges skipped, ≤ 500 chars).
- Every link, image and raw-HTML `href` / `src` whose destination is a path
  (not a URL, `mailto:` or a same-page `#anchor`) is an import of that path.
- Nothing else: inline code that looks like an identifier is **not** a
  reference (it would turn prose into 0.6-confidence name guesses), and code
  blocks record nothing in the graph (they stay searchable with
  `search_code`). Headings inside block quotes and lists, front matter and
  MDX are not extracted.

**Structured data** (`rueca-lang-data`) is parsed with pure-Rust,
span-preserving parsers — `jsonc-parser` (JSON, JSONC), `saphyr-parser`
(YAML, at the event level), `toml_edit` (TOML), `roxmltree` (XML),
`hcl-edit` (HCL / Terraform) — and small parsers built here for `.env`,
INI, `.properties` and Dockerfile:

- **Keys.** Every mapping entry is a `Key` whose local name is a **key
  path**: `database.host`; keys that need it are quoted
  (`paths."/v1/a.{b}".get`); mapping elements of arrays are `[N]`
  (`jobs.test.steps[2]`) or keyed by an identity field where the file kind
  has one (`containers["web"].env["DATABASE_URL"]`); documents of a
  multi-document YAML stream are `{N}`.

  The module name is the path with extension, so the global name is
  `k8s/web.yaml:Deployment/web.spec.replicas`.

  TOML tables and arrays of tables, INI sections, `.properties` keys
  (`server.port` split into a key path) and XML elements of known kinds
  (`pom.xml`, `*.csproj`, `AndroidManifest.xml`) map to the same shape, so
  `database.host` looks the same in YAML, TOML, INI and `.properties`.
- **Signatures and docs.** `key: <preview>` — scalars as written (≤ 80
  chars), maps `{a, b, c, … 2 more}`, arrays `[3 items]` — and the comment
  above a key (plus a trailing one) as its doc. Values of env var providers
  and of secret-looking keys (`password`, `token`, `api_key`, …) are never
  copied into signatures: `DATABASE_URL=•••`.
- **File kinds** add meaning chosen by path and shape:
  - `package.json` entry points and tsconfig `extends` → imports;
  - `pyproject.toml` scripts → references to the Python function;
  - Compose services → `Resource`, `environment` → `EnvVar` providers,
    `build` → `Image` plus imports of the context and Dockerfile,
    `depends_on` / `extends` → references / bases;
  - Kubernetes documents → `Resource` `Kind/name`, container `env` →
    providers, `configMapKeyRef` / `secretKeyRef` / `envFrom` → references
    to the ConfigMap or Secret in any manifest;
  - GitHub Actions jobs (with their `runs-on`), steps keyed by `id`, `needs`
    → references, local `uses: ./…` → imports from the repository root,
    `env` → providers;
  - OpenAPI operations → `Route` `GET /users/{id}`;
  - Terraform `resource` / `data` / `module` → `Resource`
    (`aws_s3_bucket.logs`), `variable` / `locals` → `Variable` (`var.x`,
    `local.x`), module `source` → an import of the folder, and `var.x` /
    `aws_s3_bucket.logs.arn` traversals → references within the module
    directory;
  - Dockerfile stages → `Image`, `FROM <stage>` → base, `COPY --from` →
    reference, `ENV` → providers.
- **Pointers** are exact: `$ref` (JSON Pointer), YAML aliases and merge
  keys (never expanded: an alias is one reference, so a "billion laughs"
  file costs nothing), and the kind pointers above.
- **Not indexed** (the file stays listed and searchable, status
  `skipped:<reason>`):
  - Lockfiles (by the walk),
  - Minified / notebook / HAR / GeoJSON files and data under `fixtures/`,
    `testdata/`, `__snapshots__/` (`data`),
  - Generated files (`generated`),
  - Helm templates (`template`),
  - Data files over 256 KiB that are not a known kind (`data-size`),
  - Data dumps — long root arrays, more than 5,000 keys, mostly array
    elements (`data-shape`).

  Inside a file, keys stop at depth 32, arrays at 64 mapping elements and
  files at 5,000 keys (`partial`). An OpenAPI / Swagger document is a known
  kind wherever its root `openapi` / `swagger` key sits (JSON emitters that
  sort keys write it last), and its operations stay `Route`s past the key
  cap.

**Env var and config reads in code** (the code side of the bridge) are facts
of the code packs, recognized only with file-local evidence and literal
names:

- Python `os.environ["X"]`, `os.environ.get("X")`, `os.getenv("X")` (with
  `import os` / `from os import …`);
- TS/JS `process.env.X`, `process.env["X"]`, `const { X } = process.env`,
  `import.meta.env.X`, `Deno.env.get("X")`, and `config.get("a.b")` with
  `config` imported from the `config` package (node-config);
- PHP `getenv('X')`, `$_ENV['X']`, `$_SERVER['X']`, Laravel `env('X')`,
  `config('app.name')` and `Config::get(…)`;
- Rust `std::env::var("X")`, `env::var("X")` / `var("X")` with `std::env` /
  `std::env::var` imported (and `var_os`), `env!("X")` and
  `option_env!("X")`;
- Shell `$NAME`, `${NAME}`, `${NAME:-default}`, `${NAME:?msg}` (also in
  strings and here-documents) when the file binds `NAME` nowhere (no
  assignment, `local`, `export`, `read`, `for`, …), the name is upper case
  and not a shell variable (`BASH_SOURCE`, `LINENO`, …);
- C# `Environment.GetEnvironmentVariable("X")`, and on an `IConfiguration`
  receiver (or a `Configuration` property) `config["A:B"]`,
  `GetValue<T>("A:B")`, `GetSection("A:B")` and `GetConnectionString("Db")`
  (`ConnectionStrings:Db`), namespace `dotnet` (`appsettings*.json`, `:`
  read as `.`);
- Kotlin `System.getenv("X")`, Spring `@Value("\${a.b}")` and
  `env.getProperty("a.b")` on an `Environment`, as in Java;
- Ruby `ENV["X"]`, `ENV.fetch("X")` (with or without a default) and
  `ENV.key?("X")`;
- Swift `ProcessInfo.processInfo.environment["X"]` and `getenv("X")`.

Laravel config files are PHP: the array a `config/<file>.php` returns
becomes `Key`s (`name`, `providers.cache.driver`), and `env()` calls inside
an entry are reads by that key.

**Contract hints in code** (`FileFacts::contracts`, §4.4 *Contracts*) are
found by each code pack in one pass after its definitions, so a provider
names its handler and a consumer its enclosing definition. A URL is rendered
from literals, interpolations and concatenations (a gap is a hole; a leading
interpolated base URL is dropped by the key), and from a local assigned once
in the function.

- **Python**:
  - Flask / FastAPI / aiohttp route decorators (composed with a `Blueprint`
    / `APIRouter` prefix of the file), `add_url_rule`, Django `path()` /
    `re_path()` (method `*`), aiohttp and Starlette route tables provide;
  - Calls whose callee is an HTTP verb (`get`, `_post`, `get_api_list`) or
    `request` / `_request` / `urlopen` with a path-like argument consume
    (method from the callee, a literal method argument or
    `method=self._conn.get`);
  - `x.Method` on a name the file binds to a `<mod>.XStub` (assignment,
    annotation, parameter, return type) consumes `X/Method` (`*/Method` on
    an unbound holder named `…stub`, a stub handed in as a parameter), and
    the PascalCase methods of a `…XServicer` subclass provide it;
  - Kafka producers' `send("t")` consume and consumers' topics provide a
    topic.
- **TS / JS**:
  - `app.get("/x", h)`, `app.route("/x").get(h)`, `fastify.route({…})` (in a
    file importing a server framework, or on `app` / `router` / `server`
    with an inline handler) and NestJS `@Controller` + `@Get` (composed)
    provide;
  - `fetch`, `axios`, `got`, verb wrappers and `request` with a path-like
    argument consume, and a wrapper whose URL interpolates its own parameter
    (`` `${host}/api/${endpoint}` ``) adds a consumer at each caller passing
    a literal there (one hop);
  - `new GreeterClient(…)` from generated gRPC code and
    `server.addService(GreeterService, {…})` give `Greeter/SayHello`.
- **PHP**:
  - Laravel `Route::get(…)` (also chained, `match`, `any`, `resource` /
    `apiResource` with a literal `only` / `except`, inside
    `Route::prefix(…)->group(…)` closures), Symfony `#[Route]` attributes
    (class prefix composed) and Slim / Lumen `$app->get('/x', handler)`
    provide;
  - A Laravel route is listed on the **controller method** it names, not
    on the route file (*Laravel routes*, below);
  - Guzzle-style `->get('/x')` / `->request('POST', …)`, the `Http::` facade
    and `CURLOPT_URL` consume.

  **Laravel routes.** A route names a handler in another file, so the
  pack reports the name (`ContractHint::handler`) and the resolver finds
  the node:

  | Route | Handler |
  |---|---|
  | `'Api\StateController@zip'` | `<namespace>\Api\StateController::zip`; a leading `\` is a full name |
  | `[StateController::class, 'zip']`, `['uses' => '…@zip']` | the class through the file's `use`s |
  | `StateController::class`, `'StateController'` | `::__invoke` |
  | `'zip'` inside `Route::controller(X::class)->group(…)` | `X::zip` |
  | `Route::resource('photos', X::class)` | `X::index`, `store`, `show`, `update`, `destroy`, `create`, `edit` (`apiResource`: no `create` / `edit`) |

  - The namespace is the one of the groups around the route
    (`Route::namespace('Api')`, `['namespace' => 'Api']`) under the one
    the route file is **mounted** with: a provider's
    `Route::prefix('api')->namespace($this->namespace)->group(base_path('routes/api.php'))`
    (`$this->namespace` read from the class's `$namespace` property; no
    property, no namespace, as in Laravel 8+), a `require` inside a group,
    `$this->loadRoutesFrom(…)`, `->withRouting(api: …, apiPrefix: …)`. The
    mount's prefix goes in front of the route paths.
  - A route file nothing mounts keeps its paths, `/api` first for
    `routes/api.php`; a relative handler then resolves as written, else as
    the only class whose name ends with it.
  - The row's `path` and `line` stay the route declaration; its symbol is
    the method (own or inherited), or the class when the method comes from
    vendor code. The declaration also `REFERENCES` the handler (`contract`,
    0.9), so the method's references show where it is routed.
  - A closure, a variable, an interpolated string or a namespace that is
    not literal give no handler: the row stays on the route file.
- **Go** (router or client imported in the file; generated files skipped):
  - `net/http` `HandleFunc` / `Handle("GET /x")`, gin / echo `r.GET`, chi /
    fiber `r.Get`, gorilla `.HandleFunc(…).Methods(…)` provide (group,
    sub-router and chi `Route` prefixes of the file composed; the handler is
    the last function value among the arguments, looked for inside wrapping
    calls),
  - `http.Get` / `http.NewRequest`, resty and SDK wrappers called with a
    method then a path (`c.do(ctx, http.MethodPost, "/api/generate")`)
    consume;
  - A type embedding `pb.Unimplemented<S>Server` or the server interface
    `pb.<S>Server` (a delegating wrapper), or registered with
    `pb.Register<S>Server(s, x)` (`x` a `&T{}`, the method's receiver or a
    local assigned `&T{}`), provides `S/Method` for its handler-shaped
    methods (a context and a pointer, or a stream) — in the file, and
    through a service marker `S/*` on the type that the resolver expands
    over its methods in the other files of the package;
  - A stream parameter `pb.<S>_<M>Server` gives `S/M`,
  - A unary server signature taking `*pb.<M>Request` (a version suffix may
    be dropped or follow `Request`) gives `*/M` (service unknown in the
    file), while calls on names bound to `pb.<S>Client` consume `S/M` (`*/M`
    through a `protoClient` field typed in another file).
- **Java**:
  - Spring `@GetMapping` / `@RequestMapping`, JAX-RS `@GET` + `@Path` and
    Micronaut `@Get` provide (class prefix composed) — consume on a
    `@FeignClient` / `@RegisterRestClient` / Micronaut `@Client` type, for
    `@GetExchange` and Feign `@RequestLine`;
  - `RestTemplate`, `WebClient` / `RestClient`, `HttpRequest.newBuilder` and
    OkHttp `Request.Builder` consume;
  - A class extending `XGrpc.XImplBase` provides `X/Method` for its public
    `StreamObserver` methods and calls on `XGrpc` stubs consume it.
- **Rust**:
  - actix-web / rocket `#[get("/x")]` attributes (prefixed by the file's
    `web::scope` registering the function), actix `.route("/x",
    web::get().to(h))` / `web::resource`, and axum `.route("/x",
    get(h).post(g))` (with `.nest` of a router built in the same expression)
    provide, `reqwest` calls consume;
  - The methods of a tonic service trait impl (`impl Points for S`,
    `Request<…>` → `Response<…>`) provide `Points/Upsert` (snake_case back
    to the proto's PascalCase) and calls on names bound to a `PointsClient`
    consume it.
- **C#**: no contract hints yet (ASP.NET routes and `HttpClient` calls are
  future work).

**SQL** (`rueca-lang-sql`) is read with sqlparser, not tree-sitter:

- One dialect per file (a `-- dialect:` comment, else the path — extension,
  dialect words in file or directory names — else content signals such as
  `AUTO_INCREMENT`, `SERIAL` / `$$`, `GO` / `NVARCHAR`, `PRAGMA`,
  `` `project.dataset.table` ``),
- The text cut into statements (`GO` batches, `DELIMITER` regions, `;`
  outside `BEGIN … END`),
- Each statement parsed in the file's dialect, then in the others,
- What none parses read by a token scanner (its `CREATE`, the names after
  `FROM` / `JOIN` / `INTO` / `UPDATE`, calls) and counted as a parse error.

Tables, views and dbt models are `Struct`s with `Field` columns; functions,
procedures, triggers (`table.trigger`), dbt macros and `-- name:` queries
are `Function`s; names are normalized (unquoted lower case, default schema
dropped: `public.users` is `users`) and the module name is empty, since a
database namespace is global.

Relations read become `Read` references (`REFERENCES`), DML / `ALTER` /
`DROP` targets `Write`s (`WRITES`), columns `Read` / `Write` with a
`$type:<table>` receiver when the table is certain, routines `Call`s.

dbt Jinja is masked in place (`{{ ref('m') }}` becomes the identifier `m`),
and `ref` / `source` / macro calls are also read from the Jinja itself.
PostgreSQL `$$` bodies are scanned for relations and calls; the dialect ends
every top-level signature (`CREATE TABLE users ( -- postgres`).

Facts are cached at
`<store>/facts/<sha>-<lang>-v<extractor version>-f<facts format>.bin`.
Re-indexing an unchanged file is a cache hit; bumping a pack's
`extractor_version` invalidates its entries, and changing the facts structs
(`rueca_model::FACTS_FORMAT`) invalidates every entry once. Packs whose
facts depend on the path as well as the bytes (data file kinds are chosen by
name) add a hash of the path to the key. A pack may also decline a file with
a reason (`skipped:data-shape`): the file stays listed and searchable.

**Detection** is by extension (`.rs` is Rust, `.sh` / `.bash` / `.zsh` /
`.ksh` / `.bats` shell, `.cs` C#, `.kt` / `.kts` Kotlin, `.rb` / `.rake` /
`.gemspec` / `.ru` Ruby; `.sql`, `.psql`, `.pgsql`, `.plpgsql`, `.mysql`,
`.tsql`, `.bq` SQL; `.swift` Swift), then by file name (`Dockerfile`,
`Dockerfile.*`, `Containerfile`, `.env`, `.env.*`, `pom.xml`, `Rakefile`,
`Gemfile`, `AndroidManifest.xml`, the shell start-up files `.bashrc`,
`.profile`, `.zshrc`, …; other XML stays text):

- A C header (`.h`) is C++ when the snapshot has C++ sources;
- A file name without an extension is shell when its `#!` line names a shell
  (`#!/bin/sh`, `#!/usr/bin/env bash`, `#!/usr/bin/env -S zsh -f`), which
  the indexer reads from the bytes it already loaded.

A file gets a language in the graph only when a pack for it is registered;
otherwise it is plain text (listed, content-searchable).

### 4.3 Module names and import targets

Two per-language hooks, still without guessing symbols:

- `module_name(path)` (the resolver calls `module_name_for(path, facts)`,
  which defaults to it, so a pack can read the module from the file itself —
  a Java `package` clause, a Go `package x_test`):
  - Python walks up `__init__.py` packages and source roots (`src/`,
    `pyproject` package dirs) → `shop.http`.
  - ECMAScript strips the extension → `src/util/index`.
  - PHP returns nothing (definitions already carry their declared namespace,
    which may differ from the path).
  - Go returns the package's **import path**: the `module` of the nearest
    `go.mod` plus the directory (`github.com/gin-gonic/gin/binding`), with
    `_test` appended for an external test package (`package gin_test`, read
    from the file's facts); every file of a directory with one module name
    is one package (`module_scope` = `Package`).
  - Java reads the `package` clause (`com.acme.core`; the default package is
    empty), and all files of one package form one module; Kotlin reads its
    `package` header the same way, and Kotlin and Java files of one package
    are one package (the JVM family).
  - Rust returns the file's **module path**:
    - Every `Cargo.toml` with a `[package]` is a package whose targets are
      crates (the library, `[lib] path` or `src/lib.rs`, named by `[lib]
      name` or the package name with `-` → `_`; binaries `src/main.rs`,
      `src/bin/*`, `[[bin]]`; `tests/`, `examples/`, `benches/` crates;
      `build.rs`),
    - A file belongs to the crate whose root it is or whose directory holds
      it (else the library),
    - Its module path is the crate name plus the directories and stem below
      the crate root (`rueca_index::link`; `mod.rs` names its directory).
  - Swift returns the file's **target**: a `path:` a target declares in the
    nearest `Package.swift` (read with the Swift grammar, never evaluated:
    `.target(name: "Alamofire", path: "Source")`), else the directory after
    the last `Sources` / `Source` / `src` / `Tests` / `Plugins` segment
    (`Sources/ArgumentParser/Parsing/Parser.swift` → `ArgumentParser`), else
    the top-level directory (an Xcode project without `Package.swift`, best
    effort); every file of a target is one package (`module_scope` =
    `Package`), and `import Foo` binds the target named `Foo` wherever its
    files are (`namespace_imports`). Every file is its own module.
  - Shell keeps the path with its extension (`bin/deploy`, `lib/util.sh`); a
    shell library has no package identity.
  - C# reads the namespace its types share (recorded by the pack, as Java's
    `package`; the global namespace is empty): every file of one namespace
    is one package, wherever it lives.
- `resolve_import(from, import)`: maps a specifier to a project file or to
  *nothing* (third-party, builtin).
  - Python follows relative levels and source roots (`from .http` in
    `shop/api.py` → `shop/http.py`).
  - TS/JS uses [`oxc_resolver`](https://github.com/oxc-project/oxc-resolver)
    over a virtual file system built from the snapshot: extension probing,
    `index` files, `.js` → `.ts` aliasing, `tsconfig` `paths` / `baseUrl` /
    `extends`, `package.json` `exports`, and workspace packages mounted by
    name.
  - Markdown keeps the path as the module name (`README.md:Usage` never
    collides with `README.py`) and resolves a link relative to the document
    (`/x` from the repository root): `#anchor` and `?query` are dropped, the
    path is percent-decoded and tried as written, with `.md`, `x.html` →
    `x.md`, and as a directory (`README.md`, `index.md`, …); a bare path
    that misses is retried from the root.
  - PHP maps a `use App\Models\User` to its file through Composer `autoload`
    / `autoload-dev` (`psr-4`, `psr-0`, `classmap`) of every `composer.json`
    (monorepos included), falling back to the unique `User.php` whose
    directories match the namespace; `require` / `include` with static paths
    (`__DIR__ . '/x.php'`) resolve relative to the file.
  - Go maps an import path to the package **directory** through every
    `go.mod` (longest module path wins) and the local `replace` directives
    of `go.mod` / `go.work`; standard library and third-party paths resolve
    to nothing.

    An unaliased import binds the conventional name (last path element
    without `/vN`, `go-`, `.vN`); since Go rejects unused imports, an import
    whose conventional name is never used is re-bound to the qualifier the
    file does use (`jsoniter` for `github.com/json-iterator/go`).
  - Java maps `import com.acme.Owner` (and `Owner.Pet`, static `Owner.find`)
    to `Owner.java` in the package directory under a source root — Maven /
    Gradle `…/src/<set>/java` at any depth (every module of a multi-module
    build), `<sourceDirectory>` of a `pom.xml`, literal `srcDirs` of a
    `build.gradle` — else under any directory whose path ends with the
    package path; `import com.acme.*` resolves to the package directory. JDK
    and dependency classes are not in the snapshot: external.
  - C and C++ files return nothing as module name (definitions carry their
    namespace).

    An `#include "x.h"` resolves relative to the including file, then
    through the `-iquote` / `-I` directories of every
    `compile_commands.json` and `compile_flags.txt` in the snapshot
    (`-isystem` and directories outside the repository ignored), then
    `include/`, `src/` and the repository root, then the only project file
    whose path ends with `/x.h`; `#include <x.h>` is a system header unless
    a project include directory (or `include/`) has it.
  - C# `using`s name namespaces, not files: the pack opts into
    `namespace_imports`, and the resolver binds `using A.B;` to the package
    whose module name is `A.B` (its `IMPORTS` edge goes to the directory
    holding most of its files); `using static`, aliases and project-wide
    `global using`s are described with the C# rules (§4.4).
  - Kotlin imports name packages, not paths (a Kotlin file may declare any
    package wherever it lives): with the `namespace_imports` hook, `import
    a.b.C` binds the package `a.b` of the JVM family by name, Java files
    included, and links `IMPORTS` to the directory holding most of its
    files; a Java import of a class resolves to `C.kt` when no `C.java`
    matches.
  - Rust imports are module paths normalized at their site (`self::` and
    `super::` inside inline modules folded into the file's module, see the
    crate docs, *Imports*):
    - `mod x;` is `<dir>/x.rs` or `<dir>/x/mod.rs` of the declaring file's
      module directory (`#[path]` honoured);
    - `crate::a::b` starts at the crate root, `super::` at the parent
      module, a first segment that is a module the file declares or a
      **crate of the snapshot** (a dependency of the file's package —
      renames, `path` and `workspace = true` entries followed — else any
      crate with that name, same workspace first) continues from there, and
      each further segment is a module file; the walk returns the deepest
      module file.

    `std`, `core`, `alloc` and third-party crates resolve to nothing.
    `resolve_import` maps module paths to files; the resolver walks the rest
    of a `use` path itself (inline modules, re-exports, types, §4.4).
  - Shell `source P` / `. P` (bats: `load NAME` → `NAME.bash` next to the
    test) are star imports of the path the file determines:
    - Literal paths (tried against the file's directory, then the repository
      root),
    - The script's directory through `$(dirname "$0")`, `${BASH_SOURCE%/*}`,
      `$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)` or zsh `${0:A:h}`,
    - A variable the file assigns one of those (`ROOT=…; .
      "$ROOT/lib/x.sh"`),
    - For an unknown prefix (`"$NVM_DIR/nvm.sh"`), the only file whose path
      ends with the literal tail; dynamic paths (`source "$f"`) import
      nothing.
  - Ruby files have an empty module name (constants are global). `require
    "a/b"` (also `load`, `autoload`) is `<ancestor>/lib/a/b.rb` for the
    nearest ancestor of the requiring file that has it (then `test/` and
    `spec/` roots, then the only `…/lib/a/b.rb` of the snapshot), and
    `require_relative "x"` is `x.rb` next to the file; anything else is a
    gem or the standard library. A `require` binds no names: it only gives
    `IMPORTS`.

Every resolved import becomes an `IMPORTS` File→File edge (confidence 1.0);
for documents that means "links to" (docs → docs, code files, images).
`resolve_import` may also return a **directory** (a Go package, a Java
on-demand import, a Terraform module source, a compose build context): the
edge is then `IMPORTS` File→Folder, and for package-scoped languages the
import binds the package in that directory.
An import that resolves to nothing marks its names **external**: later
references through them are never fuzzy-matched to a project symbol.

### 4.4 Resolve references (`rueca-resolve`)

**Nodes first.** One `Repository`, one `Folder` per directory, one `File` per
file, one node per definition with its global qualified name
(`shop.http` + `.` + `Session.request`). Structural edges are added with
confidence 1.0: `CONTAINS` (repository → folders → files) and `DEFINES`
(file → top-level definitions, parent → child).

**Binding environments.** For every file, the resolver computes which names
its imports bind:

- `from .http import Session` binds `Session` to the node
  `shop.http.Session`;
- `import a.b` binds `a`;
- `import * as ns` binds a module;
- Star imports bind every exported name.

Looking up a name in a module checks its own definitions, then its
re-exports (`export { x } from`, `export *`), then the names its own imports
bind (barrel files, package `__init__.py`), transitively and cycle-safe up
to depth 10.

An ECMAScript `default` import binds a definition named `default`, else the
module's explicit `default` re-export (`export default x`), else a heuristic
(the exported class or function named after the file, else the only export).

PHP files have no binding environment: their names arrive qualified (§4.2),
and the resolver looks them up in an index of PHP classes, functions and
constants by fully qualified name (case-insensitive where PHP is).

**The strategy ladder.** Each reference is resolved by trying strategies in
order; the first one that succeeds wins and stamps the edge:

| Order | Strategy (edge `strategy`) | Applies when | Confidence |
|---|---|---|---:|
| 1 | local scope (`same_module`) | no receiver; name defined in an enclosing function | 0.95 |
| 2 | self receiver (`type_resolved`) | receiver is `self` / `cls` / `this`: member of the enclosing class | 0.90 |
| 2 | …inherited / `super` (`type_resolved`) | member found in a base class (depth-first, left-to-right) | 0.85 |
| 3 | imported name (`import_resolved`) | no receiver; name bound by an import | 0.95 |
| 3 | imported module (`import_resolved`) | receiver is an imported module (`pkg.mod.f`, `ns.f`) | 0.90 |
| 3 | imported class (`import_resolved`) | receiver is an imported class (static member) | 0.85 |
| 4 | same module (`same_module`) | no receiver; top-level definition of the same file | 0.90 |
| 4 | same-module class (`same_module`) | receiver is a top-level class of the same file | 0.85 |
| 6 | unique name (`unique_name`) | no receiver; exactly one compatible non-test definition with that name in the project | 0.60 |
| 5 | typed receiver (`type_resolved`) | receiver `$type:T` (§4.2: declared, constructed or returned type known in the file): `T` resolves like a type reference, the member through its bases; a missing member of a type with a base outside the project is external | 0.85 |
| 6 | unique method (`heuristic`) | call with an unknown receiver; exactly one method with that name (≥ 4 chars, not a common builtin method like `keys`, `then`) | 0.50 |

**Members by kind.** A type's members are kept in separate slots by kind:
callables, nested types and values (fields, properties, constants).

A call looks for a callable first (then a nested type, then a value), a read
or write for a value first (then a callable that is not a constructor, then
a type), a type reference or a receiver path for a type first; each slot is
searched through the whole base hierarchy before the next.

So a Java field `code` and method `code()` do not hide each other, and a
constructor — a Java or C++ method named like its class — is reached by
calls only: a type named like an enclosing class or its superclass is that
type, never its constructor.

An ECMAScript function that owns methods (`View.prototype.render = function
render() {}`) counts as a type for `this` and `$type:View` receivers, and so
does a function or variable owning object-literal methods (`const api = {
get() {} }`, `return { next() {} }`, `export default { start() {} }`, which
the pack records as a `default` variable): `api.get()`, also through an
import, finds the member, and a bare call inside such a method never finds a
sibling method by local scope.

A name bound to a whole module (`const Queue = require("./queue")`) that is
called, constructed or used as a type is the module's default export
(`module.exports = Queue`).

Rungs and rules that the RFC 0003 packs opt into (Python, ECMAScript, PHP
and Markdown resolve exactly as above; Terraform uses directory scope; Go
uses package scope, directory imports, `$self` and `$type:`; Java uses
package scope, implicit self, typed receivers, overloads and overrides;
C and C++ use implicit self, typed receivers, declarations, overloads,
overrides and includes; Kotlin uses Java's rules with imports by package
name and the additions below; Rust uses `$self`, `$type:` and `$member:` with its
own module rules, below):

| Rule | Hook | Effect | Confidence |
|---|---|---|---|
| package scope | `module_scope` = `Package` / `Directory` | rung 4 and module lookups cover every file of the package; a top-level `T.m` (Go method) is a member of `T` | as rung 4 (0.90) |
| implicit self (rung 1b) | `implicit_self` | a receiver-less name inside a method is first a member of the enclosing class, then of outer classes (C++, Java) | `type_resolved` 0.90 / 0.85 inherited |
| namespace scope (rung 1c) | C/C++ family | a receiver-less name inside `a::b::f` is `a::b::name`, else `a::name` (exact qualified name) | `same_module` 0.90 / `import_resolved` 0.95 |
| namespace-qualified name | receiver `$ns:a` | `a::name` from the innermost enclosing namespace outwards, then global; else the bare name through includes — never an implicit member | as namespace scope |
| member chain | receiver `$member:a.b` | member `a` of the enclosing type, typed by its declaration (its first `Type` reference, in its own file), then `b`, then the name | `type_resolved` 0.85 |
| namespace macros | C/C++ family | `${M}` segments become the namespaces `M`'s definition opens (`fmt::v12`); exact lookups see through its inline namespaces | — |
| typed receiver (strategy 5) | receiver text `$type:T` | `T` resolves like a type reference (or as an exact qualified name), the member through its bases (also for Python, ECMAScript and PHP, whose packs type receivers from declarations and assignments) | `type_resolved` 0.85 |
| normalized self | receiver `$self` in `self_receivers` | the enclosing type, or the type named by the method's qualified-name prefix (Go) | `type_resolved` 0.90 |
| declarations | `Definition::is_declaration` | a C/C++ prototype or in-class declaration is replaced by its unique body; in the same file the two are one node with the body's span | as the rung |
| overloads | `overloads` | `parse(String)` / `parse(Reader)` chosen by the call's argument count, then by the static argument types the pack reports (`value$args:long`): overloads that cannot accept a known argument (a primitive that does not widen, a non-`String` for `String`) are dropped (also a C/C++ class for a pointer parameter), and of the rest the one whose parameter types equal the arguments', else the one whose primitive parameters are the narrowest, wins; else all remaining linked | as the rung, × 0.8 when several; C/C++ arity comes from the signature (default arguments optional), a C++ set spans files and only overloads visible through includes are candidates |
| overrides | `overrides` | `OVERRIDES` from a method to the same-named method of each base, paired by signature: same parameter count (overload suffix, else the signature's parameter list) and, among several, the same parameter types ; between C/C++ bodies when they exist | `type_resolved` 0.90 |
| includes | C/C++ family | `#include` is a transitive star import | as rung 3 |
| macro expansion | C/C++ family | a definition that uses a macro (a `CALLS` or `REFERENCES` edge to a `#define`) also calls what the macro's body calls, through nested macros (depth ≤ 8); a macro defined once per `#if` branch expands as its first non-release (`NDEBUG`) definition | the use's strategy, product of both edges × 0.95 |
| implicit interfaces | Go family | a type whose method names (own and promoted through embedding) cover an interface's gets `IMPLEMENTS` to it and `OVERRIDES` from each covering method; ≤ 64 implementers per interface | `heuristic` 0.50 |

A C++ example: in `double Circle::area() const { return GEO_PI * GEO_SQ(r_); }`
(in `src/shape.cpp`, which includes `geo/shape.h`), `r_` is a member of
`geo::Circle` found through the body's qualified name (implicit self, 0.90),
and `GEO_SQ` / `GEO_PI` are the header's macros bound by the include
(`REFERENCES`, 0.95: a macro is used, not called).

In `geo::Circle c(2.0); c.area();`, the receiver `$type:geo::Circle` finds
the in-class declaration of `area`, which is replaced by its unique body in
`shape.cpp` (0.85); the construction calls the class and its constructor (×
0.95).

`geo::scale(a, 2.0)` has the receiver `$ns:geo` (namespaces are not nodes):
`geo::scale` is found by its exact qualified name, and the two arguments
pick `geo::scale(double, double)`.

In `double geo::Circle::reach() const { return center_.norm(); }` (`center_`
is a `Point` field declared in the header), `$member:center_` types the call
through the field's declaration and reaches `geo::Point::norm`.

A reference to a builtin, a name bound to an external module, or a
`self` member that does not exist **stops** resolution: it is counted as an
expected miss, never fuzzy-matched. For JS/TS, "builtin" includes web and
runtime globals that a project could also define (`Request`, `Response`,
`Headers`, `Event`, `crypto`, …): an imported or same-module `Request` still
resolves through rungs 1–4, but an unbound one is never matched to a project
type by unique name. Calls to a class also call its
`__init__` / `constructor` / `__construct` (confidence × 0.95).

PHP references use the same rungs with PHP receivers:

| Strategy (edge `strategy`) | Applies when | Confidence |
|---|---|---:|
| name (`import_resolved`) | class, function or constant by fully qualified name (`new User`, `format_money()`, `User::class`) | 0.95 |
| global fallback (`import_resolved`) | unqualified function / constant not in the current namespace (`helper()` → global `helper`) | 0.90 |
| autoload file (`import_resolved`) | class not indexed under that name, found in the file Composer maps it to | 0.80 |
| static member (`import_resolved`) | `User::find()`, `Status::Active`, `Config::$cache` (through parents, traits, interfaces) | 0.85 |
| typed receiver (`type_resolved`) | `$user->save()` / `$this->repo->find()` with a declared class (§4.2); `$this->repo` also when the property is declared with a class type in a base class of another file | 0.85 |
| `$this` / `self` / `static` / `parent` (`type_resolved`) | as `self` / `super` above | 0.90 / 0.85 |
| unique method (`heuristic`) | any other receiver | 0.50 |

A PHP name outside the project (a vendor namespace such as `Illuminate\…`
in an application, `\DateTime`) is external or builtin; a member missing
from a class that extends, uses or implements vendor code (an Eloquent
model's `where`, a test's `assertSame`) is external too, and so is an
unqualified function the project does not declare (`view()`, `config()`:
framework helpers). A vendor class is never matched to a project file that
only shares its name (`Illuminate\Http\Request` is not
`app/Http/Request.php`). `rueca index` prints the three counts apart:
resolved, outside the project (external, builtin), unresolved.

Java references go through the same ladder with the RFC 0003 rules on:

| Java reference | Rule (edge `strategy`) | Confidence |
|---|---|---|
| `m()` inside a class: own, outer or inherited member | implicit self (`type_resolved`) | 0.90 / 0.85 inherited |
| `m()` bound by `import static` (single, on demand) | imported binding (`import_resolved`) | 0.95 |
| `Owner`, `new Owner(…)`: imported, or in the same package (any file) | imported binding / same module | 0.95 / 0.90 (constructor × 0.95) |
| `Owner.find()`, `Color.RED` | imported / same-package class (`import_resolved` / `same_module`) | 0.85 |
| `x.m()` with `x` declared as `T`, `new T().m()`, `((T) e).m()`, `own().m()` with `own` declared `T own()` in the file | typed receiver (`type_resolved`) | 0.85 |
| `this.m()`, `super.m()`, `this(…)`, `super(…)`; inside an anonymous class, its own and inherited members first | self / `super` (`type_resolved`) | 0.90 / 0.85 |
| several overloads with the call's argument count, not told apart by the argument types | as the rule, × 0.8 each | |
| anything else (`a.b().c()`) | unique method (`heuristic`) | 0.50 |

Overriding methods get `OVERRIDES` to the same-named method of each
resolved superclass and interface, paired by signature when the base is
overloaded (`type_resolved` 0.90), so `trace` on an interface method with
`edge_types: ["CALLS", "OVERRIDES"]` reaches the implementations,
anonymous classes included. JDK and dependency types are external; `java.lang`
names are builtins.

Kotlin references go through Java's rungs (package scope, implicit `this`,
typed receivers, overloads, overrides), plus (`rueca-resolve`,
`src/jvm.rs`):

- A member missing from a Kotlin class is looked up in its companion object
  (`Order.create()`);
- A call on a receiver that has no such member, or whose type is outside the
  project (`"x".shout()`), reaches a top-level extension function in scope,
  imported or of the package, `type_resolved` 0.85 when its receiver type
  matches (also a base or a type parameter), else a single imported one
  `import_resolved` 0.80 or a single one of the package `heuristic` 0.60,
  several unmatched candidates no edge;
- `Color.RED.hex()` finds `hex` in the enum;
- A call written without receiver inside `x.apply { … }`, `x.run { … }` or
  `with(x) { … }` (`$with:T`) is a member of `T` first, then resolves as
  written;
- A call on a value the file cannot type (`Factory.create().build()`, `val b
  = A.builder()`) uses the callee's declared return type (`$ret:`, the Rust
  pack's form).

Kotlin callables get their arity range from the signature (defaults
optional, `vararg` open), and among overloads the argument types the pack
knows choose (value types rule out others; a spread argument needs a
`vararg`; a call result takes the callee's declared return type).

Ruby references go through their own rules (`rueca-resolve` crate docs,
*Ruby*): constants are looked up as Ruby does — the lexical nesting of the
reference innermost first (`Module.nesting`: a compact `class A::B` body
does not see `A`'s constants), then the ancestors of the innermost class,
then the top level — and methods through the ancestors: prepended modules,
the class (every reopening of it), included modules (last first), the
superclass, recursively; singleton methods through `extend` and the
superclass chain. A class with an ancestor outside the project is open: a
method it does not define is external, never a guess.

| Ruby reference | Rule (edge `strategy`) | Confidence |
|---|---|---|
| `Foo`, `A::B`, `::Foo`, a superclass or mixin | constant lookup (`import_resolved`) | 0.95 |
| `m`, `self.m` in an instance method | instance method of the class or an ancestor, else a top-level `def` (`type_resolved`) | 0.90 / 0.85 inherited |
| `m`, `self.m` in a class body or singleton method; `self.class.m` | singleton method of the class or an ancestor (`type_resolved`) | 0.90 / 0.85 |
| `Foo.bar`, `A::B.new` | singleton method of the constant; `new` without one is the class and its `initialize` (× 0.95) (`import_resolved`) | 0.85 |
| `x.m` with `x = Foo.new`, a `sig` / RBS type, `T.let`, `@x` assigned `Foo.new` | instance method of `Foo` (`type_resolved`) | 0.85 |
| `a.b.m`, `helper.m` (a call's result) | the callee's declared return type (`#: -> T`), then as above (`type_resolved`) | 0.85 |
| `super` | the same method after the enclosing class in its ancestors (`type_resolved`) | 0.85 |
| an alias (`alias n o`) | the method it names | as the rule |
| `x.m` with `x` of unknown type | the only non-test instance method named `m` (≥ 4 characters, not a core-class method such as `each`, `fetch`) (`heuristic`) | 0.50 |

Rust references go through the same ladder with Rust's module semantics
(`rueca-resolve` crate docs, *Rust*): a name in a module is one of its
items, else what its `mod`, `use` (leaves, re-exports, globs) and `extern
crate` declarations bind, and a `use` path is walked from its anchor
(`crate`, `self` / `super`, a name in scope, a crate) through module files,
inline modules, types and re-export chains.

Path qualifiers used in code (`crate::a::f()`, `super::g()`,
`serde_json::to_string(…)`) are bound by synthetic imports the pack adds for
them.

Names have Rust's two namespaces: a call or a read looks for a function,
constant or constructor, a type reference and a path segment for a module or
type, so `mod sleep; pub use sleep::sleep;` binds the module for
`time::sleep::Sleep` and the function for `time::sleep(d)` or `sleep(d)`
after `use tokio::time::sleep`.

Types bind in scope — declared, imported or named by path; by name alone
only in the file's own crate — so a same-named type of another crate (mio's
`TcpStream` for tokio's) is never a guess, and test code (`#[cfg(test)]`
modules, also module files declared by `#[cfg(test)] mod mocks;`) never
binds for other code.

| Rust reference | Rule (edge `strategy`) | Confidence |
|---|---|---|
| `f()` in the same module; a nested function or an item of the enclosing inline module | same module / local scope | 0.90 / 0.95 |
| `f()`, `T` bound by `use` (also through `pub use` chains and globs) | imported binding (`import_resolved`) | 0.95 |
| `m::f()`, `crate::a::f()`, `super::f()`, `other_crate::f()` | imported module (`import_resolved`) | 0.90 |
| `T::new()`, `E::V` through an import / a type of the file | imported / same-module type (`import_resolved` / `same_module`) | 0.85 |
| `self.m()`, `Self::f()`, `self.field` in an `impl` (the type may be declared in another file) | self receiver (`type_resolved`) | 0.90 |
| `x.m()` with `x` typed from the file (`$type:T`), `self.a.m()` through declared field types (`$member:a`); trait default methods through the type | typed receiver (`type_resolved`) | 0.85 |
| `x.m()` on a generic `T: Tr`, `impl Tr` or `dyn Tr` | the trait's method (`type_resolved`) | 0.85 |
| `x.m()` where `x` holds the result of a call the file cannot type (`let s = Store::open(p)?;`, `make().build()`): the callee's declared return type, `Self` and `Result<Self>` / `Option<Self>` through `?` / `unwrap()` included (`$ret:`) | typed receiver (`type_resolved`) | 0.85 |
| `x.m()` with an unknown receiver: one trait method (its implementations count as it), or one method, of that name | `heuristic` | 0.50; several candidates: no edge |
| `T` named by nothing in scope: the only type of that name in the file's own crate (never another crate's) | `unique_name` | 0.60 |
| `my_macro!()` with no import (`#[macro_use]`): the only `macro_rules!` of that name | `unique_name` | 0.60 |
| `#[tokio::main]`, `#[instrument]` (a `Decorator`): the attribute's path like a call path, through re-exports to the `#[proc_macro_attribute] pub fn` | imported module / binding (`import_resolved`) | 0.90 / 0.95 |

Items of an `impl` block are attached to the type their self type names
(resolved in the item's scope, wherever the type is declared); `impl Tr for
T` adds `IMPLEMENTS` `T` → `Tr`, makes `Tr` a base of `T` (its default
methods are found through `T`) and `OVERRIDES` from each item to the
trait's (`type_resolved` 0.90); a blanket impl (`impl<T: B> Tr for T`)
overrides the trait's items and its items are the by-name targets. Rust
types are open: a member missing from one is external (a derive, a
blanket implementation outside the project), and so is a method call on
an unknown receiver whose name no project method has or that is a common
standard-library method (`unwrap`, `iter`, `insert`, …).

C# references go through the same ladder with the Java rules and the
`csharp` module of the resolver (crate docs, *C#*):

| C# reference | Rule (edge `strategy`) | Confidence |
|---|---|---|
| `M()` inside a type: own, outer, inherited or other-partial-part member; a local function | implicit self / local scope | 0.90 / 0.85 inherited / 0.95 |
| `Order`, `new Order(…)` in the file's namespace (any file), an enclosing namespace, the global namespace | same module / `import_resolved` | 0.90 (constructor × 0.95) |
| `Order` bound by `using A.B;`, `using X = A.B.Order;` or a `global using` of the project | imported binding (`import_resolved`) | 0.95 |
| `Shout()` bound by `using static A.B.Util;` (a project member wins over a library one) | imported binding (`import_resolved`) | 0.95 |
| `Util.M()`, `Outer.Inner.M()`, `A.B.Util.M()` (a namespace path, absolute or relative to an enclosing namespace) | imported / same-module type (`import_resolved` / `same_module`) | 0.85 / 0.90 |
| `x.M()` with `x` declared as `T` (`$type:T`), `this.M()`, `base.M()`, `: base(…)`, `: this(…)` | typed / self / base receiver (`type_resolved`) | 0.85 / 0.90 |
| `Make().M()`, `(await GetAsync()).M()`: the callee's declared return type (`$ret:`; `Task<T>` awaited is `T`) | typed receiver (`type_resolved`; `heuristic` 0.50 when the callee was a guess) | 0.85 |
| `x.Ext()` with no member `Ext` on `x`'s type: the extension method whose `this` parameter is that type or one of its bases, all candidates in one static class | typed receiver (`type_resolved`) | 0.85 |
| several overloads fitting the call, scored by C# conversions (exact type > type parameter > conversion; for an unknown argument a type parameter > a type > `object` / `params`); the best ties are all linked | as the rule, × 0.8 each when several | |
| anything else | unique method (`heuristic`) | 0.50 |

The parts of a `partial` type share their members and bases, so a member
declared in one file is found through the other's node. Overriding methods
and interface implementations get `OVERRIDES` as in Java. Base class
library and NuGet types are external; `System`, `Microsoft` and common
library types and methods are builtins unless a project namespace has the
same head.

In the example: `self.send` matches rung 2 → 0.90; `Session` matches rung 3
→ 0.95; `Session().request` has the receiver `$type:Session`, so rung 5
applies → 0.85.

Shell references are resolved by the `shell` module (`rueca-resolve` crate
docs, *Shell*): bash looks a function up by name when the command runs, so a
name is:

- The file's own file-level definition (`same_module`, 0.90),
- Else the only definition among the files it sources, transitively
  (`import_resolved`, 0.95; definitions in two sourced files: nothing, which
  one runs depends on the order),
- Else the only non-test shell function of that name in the snapshot
  (`unique_name`, 0.60: a library calling a sibling library its entry script
  sources).

A `$script` call (`./deploy.sh`) is a `CALLS` edge to the script's `File`
node (`import_resolved`, 0.90), so `trace` on `bin/deploy` lists who runs
it; an env read of a variable a sourced file assigns is a `REFERENCES` edge
to that variable instead of a `READS` of `$env:NAME`.

SQL references are resolved by the `sql` module (`rueca-resolve` crate docs,
*SQL*): a name matches every SQL definition with that normalized qualified
name, and the candidates are narrowed by place:

- One earlier in the same file (`same_module`, 0.95),
- Else the effective definition by migration order (Flyway `V1_2__`,
  timestamps, numeric prefixes: the latest at or before the referencing
  migration, 0.90, or the latest overall from outside the set, 0.85),
- Else one later in the file,
- Else the nearest directory when it holds one file of candidates (0.85;
  Sakila's six dialect copies of `actor` each resolve to their own
  directory).

A name written with fewer or more qualifiers (`users` ↔ `app.users`) is a
`unique_name` guess at 0.60; anything still ambiguous resolves to nothing. A
name without receiver first matches the CTEs of the enclosing definitions;
`$type:T` receivers are columns of `T`.

**From reference kind to edge kind.**

| Reference | Edge |
|---|---|
| `Call`, `New` | `CALLS` (+ `TESTS` when a test calls non-test code) |
| `Decorator` | `DECORATES` (decorator → decorated definition) |
| `Type` | `REFERENCES`, or `INHERITS` / `IMPLEMENTS` for a class's own base list |
| `Throw` | `THROWS` |
| `Read` | `REFERENCES` |
| `Write` | `WRITES` |
| `EnvVar`, `ConfigKey` | `READS` (the bridge, below) |
| `DataRef` | `REFERENCES` (data pointers, below) |

**The code ↔ config bridge and data pointers** (RFC 0003 §6–§7; Go emits
env var reads — `os.Getenv("X")`, `os.LookupEnv` — and viper config key
reads; Java emits env var and Spring config key reads; C and C++ emit `getenv("X")`
reads; Rust emits `std::env::var("X")`, `env!("X")` and `option_env!("X")`
reads; shell emits `$NAME` reads of unbound upper-case names and its
`export` / `declare -x` / `NAME=value cmd` providers; C# emits `Environment.GetEnvironmentVariable("X")` and .NET
configuration key reads; Kotlin mirrors Java). These
references never go through the
ladder: they match exact names only, so an env var or a key path can never
be fuzzy-matched to a code symbol.

- An `EnvVar` read (`os.getenv("DATABASE_URL")`, `process.env.X`) gets a
  `READS` edge to the **canonical env var** `$env:DATABASE_URL`, a
  file-less `EnvVar` node created when anything reads or sets the name
  (`contract`, 0.95). Every `EnvVar` *definition* — a `.env` line, a
  compose / Kubernetes / GitHub Actions `env` entry, a Dockerfile `ENV` —
  is a provider with a `WRITES` edge to it (1.0). Config that reads env
  (Spring `${DB_URL}`) reads from its `Key`, so chains compose: function
  → `READS` → key → `READS` → env var ← `WRITES` ← manifest.
- A `ConfigKey` read (`config('app.name')`, `@Value("${server.port}")`)
  carries a namespace; it gets `READS` to every `Key` with that key path in
  the namespace's config files (`spring`: `application*` / `bootstrap*`,
  every profile; `laravel`: `config/<file>.php`; `dotnet`:
  `appsettings*.json`; `node-config`: `config/*`; `viper`: `config.*` or
  the files `SetConfigName` names) at 0.90; without a scope match, to the
  only `Key` in the snapshot with that path (`unique_name`, 0.60);
  several candidates → nothing.
- A `DataRef` (`$ref`, a YAML alias, `COPY --from`) points at a key path:
  in the same file (1.0), in its package (Terraform directory, 0.95), in an
  imported file (`./user.yaml#/User`, 0.95), at a global qualified name
  (`pyproject` scripts → a Python function, 0.95) or in any data file
  (unique, 0.60). Bases of data definitions (YAML merge keys, compose
  `extends`, Dockerfile `FROM <stage>`) resolve the same way into
  `INHERITS`.

**Contracts** ([RFC 0006](rfcs/0006-org-graph.md) phase 4). Packs also emit
contract hints (`FileFacts::contracts`): a route or spec operation a file
*provides* (an OpenAPI `Route`, a `.proto` `rpc`), an endpoint it *consumes*
(an HTTP or RPC call), each with a canonical key (`rueca_model::contract`:
`GET /users/{}` — every parameter segment `{}`, host, query and trailing `/`
dropped — or `pkg.Service/Method`).

Every hint becomes a row of the segment's contract table on its owner's node
(the handler, `Route` or `RpcMethod`; else the file), and keys that match
within the snapshot become `contract` edges: consumer → provider `CALLS`,
code provider → spec provider `IMPLEMENTS`, at:

- 0.9 (same key),
- 0.85 (a provider `{}` segment stands for a literal one, or an RPC key
  without package),
- 0.7 (a `*` method, or an RPC key `*/Method` whose service the code does
  not name),
- 0.5 each when several providers tie.

Code-to-code and spec-to-spec providers never link; unmatched consumers stay
in the table (dangling).

Providers that are tests or in test files (a test path, or a Go `_test.go`
file: `rueca_model::contract::is_test_source`) keep their rows but are never
match candidates, here and across repositories, so a fake sidecar does not
take a client's calls from the real server. A `*/M` provider row of a node
that also provides `S/M` is dropped.

Duplicate edges `(src, dst, kind)` are merged keeping the best strategy, the
highest confidence and the first evidence. **Evidence** is the file and span
of the reference: this is what `trace` returns as `call_site`.

### 4.5 Write the segment (`rueca-segment`)

The resolved graph is frozen into one segment file plus content packs. Each
component exists because a tool needs it:

| Component | What it is | Used by |
|---|---|---|
| node table, file table | every node / file with its metadata | all tools |
| CSR adjacency, out and in | edges grouped by source and by destination, sorted by kind | `trace`, `get_symbol` |
| edge metadata | confidence, strategy, evidence span per edge | `trace` |
| name indexes | node ids sorted by qualified name and by name | symbol lookup (`get_symbol`, `get_snippet`, `trace`) |
| file → symbols | symbol nodes per file, sorted by position | `get_file_outline`, `search_code` (enclosing symbol) |
| contract table | every contract hint on its node: side, kind, canonical key, raw text, span, framework (optional component `contracts`) | the organization linker, `list_contracts` |
| tantivy symbol index | BM25 over name, qualified name, signature, path, docstring and the symbol's source (`body`, from the content packs) | `search_symbols` |
| bodiless set | C/C++ functions and methods whose source has no body (prototypes, in-class declarations), for the declaration prior | `search_symbols` |
| trigram index | which files contain each 3-byte sequence | `search_code` |
| content packs | zstd-compressed file contents by blob SHA | `search_code`, `get_snippet` |
| symbol vectors | with `rueca index --embed`: one int8 vector per callable, type and Markdown section, its node, its vector key and a per-row scale, plus the model record (optional components `vectors.meta`, `vectors.nodes`, `vectors.keys`, `vectors.scale`, `vectors.data`; §10) | `search_symbols` in `hybrid` / `semantic` mode |

The segment is written to a temp file and atomically renamed; the catalog
then points the indexed root at it. Query time never reads the working tree.

The store directory holds `catalog.json`, `segments/<id>.rcseg`,
`packs/<id>.rcpack` with the blob index `packs/index.rcpi`, `orgs/`,
`refs/`, `tmp/` and `.lock`. Segment ids are
`<repo-slug>-<commit12>-<unix seconds>-<16 hex digits>` and pack ids
`<unix seconds>-<16 hex digits>`: 64 random bits, so two indexers writing
one commit in the same second never collide.

A segment's meta lists the packs holding its blobs (`packs`: the pack it
added plus the packs its known blobs came from), so a service store can copy
exactly what a snapshot needs ([RFC 0008 §5.9](rfcs/0008-service-mode.md)).

Several indexers may write one store at once: every read-modify-write of
`catalog.json`, `packs/index.rcpi` and an organization's `org.json`, and
organization garbage collection, runs under an exclusive file lock on
`.lock` (a writer waiting more than 60 s fails, naming the lock file);
parsing, resolution and segment writing run unlocked, and readers never
lock.

Every component is BLAKE3-checksummed when a segment opens, except the
vector bulk (`vectors.keys`, `vectors.scale`, `vectors.data`): their bounds
and lengths are checked at open and their checksums on the first dense use
in a process, so lexical queries never pay for them. Readers ignore
components they do not know, so a segment with vectors opens in an older
build of format 2.

Besides those, the store holds a **vector
cache** (`<store>/vectors/<embed key>/`, or `$RUECA_VECTOR_DIR`): the f16
vector of every text ever embedded under one embed key, at the model's full
width, keyed by its vector key (BLAKE3 of the embed key and the text), so
worktrees, branches and repositories of one store embed a text once (§10).

**Ref snapshots** ([RFC 0006 §9.3](rfcs/0006-org-graph.md#93-phase-3--implemented)).
`rueca index [PATH] --ref <name>` indexes a branch, pull request (`pr/<n>`),
tag or commit of PATH's repository without touching its working tree:

- The name is resolved with `gix` (a branch or pull request missing locally
  is fetched from `origin`; a tag or commit too),
- The commit's tree is written blob by blob to
  `<store>/refs/<repo-slug>[--<path-slug>]-<hash>/<ref-slug>/` (the hash of
  the repository id and the root's path inside its repository, so neither
  ids with one slug nor two subdirectory roots of one repository share an
  export),
- That export is indexed like any root, its snapshot pinned to the ref
  (`ref` = the name, `commit`, never dirty) under the repository's own id.

The catalog entry carries `ref_name`, so one repository id groups its
working tree and its ref snapshots; tools read the working tree unless `ref`
names another snapshot, and a `ref` list (`["main", "feature/x"]`) reads
several side by side, collapsing what is identical (§6, *Responses*).

The facts cache is keyed by blob, so a second ref only re-extracts the files
that differ (its walk, resolution and segment write are paid in full: in a
debug build a second ref of a small repository costs about as much as the
first, RFC 0006 §9.3); re-indexing a ref at the same commit does nothing,
and `--ref <name> --remove` drops the snapshot and its export.

### 4.6 The organization layer (`rueca-segment` `org`)

When repositories are configured as an organization (`rueca-org.toml`,
[RFC 0006](rfcs/0006-org-graph.md)), Rueca keeps one more structure on top
of the repository segments, which do not change: an **organization symbol
index**, so a question asked of the whole organization gets one ranking.

- **Segments side by side.** Every segment already embeds a tantivy index
  of exactly one tantivy segment (doc id = node id). The organization index
  is a tantivy index whose segments are those, copied unchanged out of the
  bundles into `<store>/orgs/<name>/index/` — same schema, tokenizer, body
  text and priors, nothing re-tokenized. tantivy computes BM25 statistics
  over all segments of an index, so a document scores the same way whichever
  repository it comes from: scores are comparable by construction. A hit is
  (repository, node id), mapped back to the repository's segment for ids,
  paths and the graph.
- **Incremental.** `rueca index --org <file> <root>` (or a plain `rueca
  index <root>` of a member) re-indexes that repository with the normal
  pipeline, then replaces only its part: the new segment's tantivy files are
  copied in, the old ones dropped from the list. Other repositories are not
  touched. On the benchmark's first, 21-repository organization this took
  70–140 ms (mostly fsyncs), against 0.2–4.7 s for indexing the repository
  itself; on today's 42-member organization, with routing profiles and link
  sets included, re-indexing micropython updates the organization layer in
  504 ms against 2,681 ms (`docs/bench/alpha-results.md`).
- **Generations.** The list of repositories (id, root, snapshot, the store
  segment and tantivy segment of each) plus the index schema is an immutable
  **generation** file; `orgs/<name>/org.json` points at the current one and
  is swapped atomically after the new generation is written. A query reads
  the pointer once and keeps that generation (and its files) for its whole
  duration; the previous generation is kept so running readers finish, older
  ones are garbage-collected with the files and store segments only they
  used.
- **Scope and visibility inside the index.** A query names the repositories
  the caller may read (local mode: all) and the ones it selects (`repo`).
  Both are applied inside tantivy: BM25 statistics are summed over the
  visible repositories only and the collector skips unselected segments
  before scoring, so results, totals and scores never depend on a repository
  the caller cannot see, and narrowing `repo` keeps organization-wide scores.

- **Repository routing.** Each repository of a generation has a **profile**
  (`orgs/<name>/profiles/<segment>.json`): its id and the names of the
  packages it publishes, manifest descriptions and the head of its README,
  the names of its 64 most referenced symbols (distinct callers, referrers,
  subclasses) and its 64 most frequent directory names and file stems.

  A query in organization mode also scores the visible repositories with two
  signals, each min-max normalized over them and mixed half and half:

  - Where the query's terms occur (CORI, the classic resource-selection
    score, read off the organization index: the number of a repository's
    symbols holding a term in their name, path or source is one dictionary
    lookup per term and repository segment);
  - BM25 over the profiles (name × 3, about × 1, symbols × 1, paths × 0.5).

  The best repository gets relevance 1; every symbol score of a repository
  is multiplied, inside the top-k, by `((0.25 + r) / 1.25)²` — a prior, so a
  strong match in another repository still surfaces. `list_repositories`
  with `query` returns that ranking.

  On the benchmark's earlier 35-instance calibration split this lifted
  organization File Acc@5 from 0.64× to 0.92× the single-repository value;
  on today's organization suite the same default gives 0.85× on the 120
  gated issues and 0.78× on the 29 calibration ones (`bench/README.md`, *Org
  scenarios*; RFC 0006 §9.2).
- **The link layer: packages.** `rueca index --org` also builds a **package
  registry** from each repository's manifests (`package.json` names, Python
  distributions and their top-level packages, `go.mod` modules, Composer
  PSR-4 namespaces, Maven / Gradle artifacts with their Java packages, C /
  C++ `include/` directories, Cargo packages with their library crate name,
  C# projects (`*.csproj`: NuGet `PackageId` / `AssemblyName`) with their
  namespaces) and records the imports each repository's own pack could not
  resolve inside it.

  A repository that imports (or, by its manifests, requires) a package
  another one publishes depends on it; the consumer and its dependencies are
  then resolved **together** by the normal resolver (`rueca-index` `link`):

  - The dependencies' files are mounted under a private prefix,
  - Each keeps its own module names and resolves its own imports with its
    repository's configuration,
  - An import the consumer could not resolve is resolved by the **publishing
    repository's pack against that repository's project** (its workspaces
    and `exports`, source roots, `go.mod`, PSR-4 map).

  The strategy ladder does the rest, so `import { renderButton } from
  "@acme/ui"`, `acmelib.charge(…)`, `kit.Retry(3)`, `Money::of(3)` and
  `Strings.shout("x")` become `IMPORTS` and `CALLS` / `INHERITS` /
  `REFERENCES` / `DECORATES` edges into the other repository, with the
  strategy, confidence and evidence they would have inside one.

  Kept are edges between a consumer node and a dependency node, never
  through the name-matching rungs (`unique_name`, `heuristic`), never into a
  dependency's tests or into a name the consumer defines itself, and never
  written in a dependency's file (a dependency cannot name its consumer).
- **The link layer: contracts** (RFC 0006 phase 4). The analysis also
  records the distinct keys of each repository's **contract table** (the
  routes, OpenAPI operations and `.proto` RPC methods it provides, the HTTP
  and RPC calls it makes; §4.4, *Contracts*).

  A repository depends on another when one of its consumed keys matches a
  key the other provides, or its server code provides a key matching a spec
  the other publishes; such a dependency is not mounted for the joint
  resolve (no packages are involved): its edges come from the contract
  tables alone, with the same matcher as inside one snapshot
  (`rueca_model::contract::best_matches`).

  The calling definition gets `CALLS` to the handler and to the spec
  operation, a server handler `IMPLEMENTS` to the spec operation of another
  repository, all `strategy: contract` with the call site as evidence, in
  the **same link set** as the package edges — so versioning, recompute on
  change, refs, the remap of incoming edges at a ref and visibility apply
  unchanged.

  Ambiguity is decided over the caller's own providers and every
  dependency's: two handlers matching equally well, one in the caller's
  repository and one in another, give the cross-repository edge 0.5; a
  better match in its own repository leaves none. Calls matched by no
  visible provider are **dangling**: `list_contracts` computes them per
  query, nothing is stored.
- **Link sets are versioned with the generation.** A consumer's edges are
  stored as one file (`orgs/<name>/links/<segment>-<hash>.bin`), keyed by
  its segment and its dependencies' segments; the generation records the
  dependencies each set was computed against. An update recomputes exactly
  the consumers whose own segment, one of whose dependencies, or whose set
  of dependencies changed — re-indexing a library re-links its reverse
  dependencies, nothing else.
- **Refs in the organization** ([RFC 0006 §9.3](rfcs/0006-org-graph.md#93-phase-3--implemented)).
  A member's ref snapshots — the `refs = [...]` of its `[[repo]]` in
  `rueca-org.toml`, and any `rueca index <member> --ref <name>` — are
  **entries of its repository** in the generation, next to the default entry
  (the member root): an export belongs to the member whose repository id it
  carries.

  Each entry has its own store segment, tantivy segment (the organization
  index lists the default **and** the ref segments), profile
  (`profiles/<segment>.json`) and link set (`links/<segment>-<hash>.bin`); a
  generation written before refs reads unchanged. An update reuses every
  entry by (root, segment) on its own, so refreshing a ref copies, profiles
  and links that ref only.

  A ref's link set comes from its own imports and points into its
  dependencies' **default** entries, so a ref never re-links another
  repository; a view that reads a library at a ref sees the consumers' edges
  remapped to the ref's nodes by (label, qualified name, path), and loses
  those whose target the ref no longer has.

  - `rueca index --org <file>` syncs the file's refs and refreshes the ones
    indexed earlier (a `url` member's branches are fetched from the remote
    first),
  - `rueca index --org <file> <member> --ref <name> [--remove]` handles one,
  - A plain `rueca index <path> --ref <name>` updates the organizations
    holding the repository,
  - `rueca status` lists `main@… + feature/x@…` per repository,
  - `rueca links --org <org> --repo <id> --ref <name>` prints one ref's link
    set.

  At query time `ref` picks the entries a call reads — `repo: A, ref: pr/7`
  is the organization with A at `pr/7` and every other repository at its
  default — and search statistics, routing and `trace`'s link edges are
  computed over that view.
- **Across repositories at query time.** `trace` follows link edges in
  both directions: callers of a library function include its callers in
  other repositories, each node carrying its snapshot (`s`). A link edge is
  returned only when both repositories are visible to the caller.
  `list_repositories` names each repository's packages and the
  repositories it depends on; `list_contracts` lists the contract tables
  with each row's counterparts in the visible repositories (and the
  dangling calls); `rueca links --org <org>` lists every edge, contract
  edges marked `via: contract`.

The repository graph stays the unit of work: `get_symbol`, `get_snippet`
and outlines read the repository segment of the id they are given; only
`trace`, `list_contracts` (counterparts) and routing look across
repositories.

### 4.7 The service store (`rueca-storage`, `rueca-service`)

[RFC 0008](rfcs/0008-service-mode.md) phase 0. A service keeps the store of
record in object storage and every process keeps a **mirror**: a local store
directory with the layout above.

`rueca-storage` is the object layer behind a `Storage` trait (`get`,
`get_if_changed`, `get_range`, `get_to_file`, `put_new`, `put_new_file`,
`put_if`, `list`, `delete`) with three backends:

- `memory://<name>` (shared by name inside a process),
- `file:///dir` (an exclusive lock on `<dir>/.lock`, BLAKE3 e-tags),
- `s3://bucket/prefix` / `gs://bucket/prefix` (`rusty-s3` signing over
  `ureq` with the platform's TLS roots; `If-None-Match: *` for a create,
  `If-Match` or `x-goog-if-generation-match` for an update),

and `cas_update`, a read-modify-write loop over a JSON object that retries
on a lost race.

The bucket holds:

- `store.json`,
- One `repos/<repo-dir>/catalog.json` per repository (its refs, each with
  its snapshots newest first: commit, segment id, packs, bytes, version),
- That repository's `segments/` and `packs/`,
- The organization's `orgs/<name>/` exactly as on disk (`org.json` pointer,
  immutable generations, index, profile and link files).

Immutable objects are only ever created; the catalogs and the pointer are
written by compare-and-swap, so two indexers never lose a registration and
no lock exists in the bucket.

`rueca-service` moves things between the two:

- **publish** uploads the packs a snapshot lists (`SegmentMeta.packs`) and
  its segment, then adds the snapshot to the repository catalog — idempotent
  by `(ref, commit)`, trimmed to the retention of its ref kind — and
  re-uploads any listed pack a concurrent collection removed;
- **pull** downloads a repository's snapshots into the mirror and registers
  them under synthetic roots (`<mirror>/repos/<repo-dir>` for the default
  ref, `<mirror>/refs/<repo-dir>/<ref-slug>` for the others, the same places
  `rueca index --ref` would use) so the organization layer and the query
  engine open them as in local mode;
- **publish_generation** uploads a generation built on the mirror and swaps
  `org.json` by compare-and-swap (a second updater loses and rebuilds);
- **pull_generation** does the reverse behind a conditional GET and writes
  the local pointer last;
- **collect_garbage** marks every object a catalog or a kept generation
  names, records the rest as candidates once older than a grace period (24
  h) and deletes a candidate only in a later round, a grace after it was
  recorded, if nothing references it by then — publishes take their objects
  off the candidate list first — expiring closed pull requests and
  over-retention snapshots on the way.

`rueca status --store-url <url>` reads a bucket directly.

**The query role** (`rueca serve`, crate `rueca-serve`, RFC 0008 phase 1) is
a replica: its disk cache (`[store].cache_dir`) is such a mirror.

A watcher calls `pull_generation` every `[store].poll` (5 s) with the
version of `org.json` it last read — one conditional request when nothing
changed — and a new generation is downloaded whole, installed, warmed, and
segments the generation no longer names are evicted above
`[store].cache_bytes`.

Ready means warmed: `/readyz` answers 200 (and names a new generation) only
after a `list_repositories` and a one-result `search_symbols` through the
serving engine have opened the organization index, its routing profiles and
every default segment into the engine's caches
(`rueca_generation_warm_seconds`), so the first call opens nothing. The
engine re-reads the local pointer on every call, so a request arriving
during a later generation's warm-up already reads it and opens what it needs
itself.

`POST /mcp` runs Rueca's own MCP core (`RuecaServer::handle`, synchronous)
once per request with a fresh session:

- A tool call runs on a blocking thread with the caller's `Visibility` — the
  union of the repository globs its static token or OIDC rules grant,
  matched against the generation's repository ids (none: an empty
  organization) — under the query deadline: the call gets `deadline = now +
  [http].query_deadline` through `Engine::respond_with`;
- The engine checks it cooperatively where work loops (per tantivy segment
  and over-fetch round of a symbol search, per file of a content scan, every
  64 items of `trace`'s traversal, outlines and the multi-ref collapse),
  returning `DeadlineExceeded`, which the transport answers as JSON-RPC
  -32001;
- A blocking thread cannot be cancelled from outside, so a `tokio` timeout
  of the same length is only a backstop.

Authentication (static `rueca_` tokens, OIDC with JWKS discovery), `Host` /
`Origin` checks, rate limits per IP and per principal, Prometheus metrics
and JSON logs sit in front of it ([tools.md, *Over
HTTP*](tools.md#over-http)).

**The indexer role** (`rueca serve --role indexer`, or `all` with the query
role in one process; RFC 0008 phase 2) keeps the store current without a
queue or a database: everything is an object written by compare-and-swap.

Each repository has a **job object** (`jobs/<repo-dir>.json`) holding its
*desired state* — ref → commit — a state (`pending`, `leased`, `done`,
`failed`), a priority (0 never indexed, 1 default branch behind, 2 pull
request behind, 3 branch behind, 4 tag missing) and a lease.

One indexer holds `leases/org-updater.json` (60 s, renewed every 20 s, taken
over 30 s after it ends) and runs the **updater**: every
`[indexing].updater_tick` (5 s) the reconciler:

- Gives every `[[repo]]` a catalog and a job,
- Lists each repository whose poll is due with `git ls-remote --symref` (the
  next poll comes after half the time since its refs last changed, between
  45 s and 8 h; at most 8 per host at once; a `429` pauses the host);
- Merges the default branch, the branches and tags matching the configured
  globs and, when enabled, pull request heads into the job — a branch the
  host stopped listing leaves the job and the catalog, a vanished pull
  request gets `closed_at`.

Then the updater pulls every repository whose job changed into its own
mirror, rebuilds the organization with `update_org_with` and publishes the
next generation (a second updater loses the pointer's compare-and-swap and
rebuilds on the winner's); hourly it expires pull requests and on-demand
refs unread for `[retention].pr_idle` (query replicas write one
`reads/<day>/<hour>-<replica>.json` per hour naming the refs their calls
read) and collects garbage.

Every indexer, every `[indexing].discover` (5 s):

- Lists `jobs/`,
- Re-reads the objects whose e-tag changed,
- **Leases** the most urgent leasable job (pending, a failed one past its
  back-off of `min(10 min × attempts, 120 min)`, or a lease that ended more
  than 30 s ago — the epoch increments) with a conditional write;
- It runs the job's refs, default first, into its staging store
  (`[indexing].facts_dir`, whose `facts/` is the facts cache) and publishes
  each snapshot, renewing the 15-minute lease every 5 minutes,
- Then finishes the job (`done`, or `pending` again when the desired state
  moved meanwhile; a ref that fails alone backs off alone) or fails it when
  refs failed and none is at its desired commit (so a looping on-demand ref
  never holds back the default branch).

A lease another indexer took makes every later write of the old holder fail;
what it already published is idempotent by `(ref, commit)`.

Each ref runs in three steps:

- **Fetch**: the repository's bare mirror
  (`[indexing].mirror_dir/<repo-dir>.git`) gets exactly the desired commit,
  `git fetch --depth=1 --no-tags --atomic --no-auto-maintenance
  --filter=blob:limit=<max_bytes + 1> <url>
  +<commit>:refs/rueca/commit/<commit>` with protocol v2, only `https` and
  `ssh` allowed, `GIT_NO_LAZY_FETCH=1` and no prompt; a host that refuses a
  commit by id gets the ref name fetched instead, and a tip that is no
  longer the desired commit means "moved, retry later".

  Blobs over the budget stay on the host; a mirror is never repacked and is
  re-created after `[indexing].mirror_max_age` (7 days).
- **Export**: the commit's tree is read with `gix` from the bare mirror
  into a scratch directory of the staging store; a blob the filter left out
  is not an error but a gap, listed in the file table as `skipped:size`
  with its blob id and no content.
- **Index**: a child process of the same binary, the hidden `rueca
  index-worker`, reads one JSON request on stdin (the `IndexOptions`, the
  budget, the gaps), indexes into the staging store (sharing its facts
  cache) and writes `{"ok": <report>}` or `{"error": {"stage", "message"}}`
  on stdout, logging JSON lines on stderr that the parent forwards.

  The parent sets `RLIMIT_AS` (24 GiB; not enforced on macOS), `RLIMIT_CPU`
  (4 h) and `RLIMIT_CORE = 0` before `exec` and kills the child after
  `[indexing].worker.wall_time` (30 min): a crash, an abort, an allocation
  storm or a parser that loops fails that ref alone, with the signal or
  limit and the child's last log lines as the reason, and the indexer
  carries on.

`POST /admin/index {"repo", "ref"}` resolves a tag, branch, `pr/<n>` or full
commit on the host and adds it to the desired state, `DELETE /admin/refs`
removes a ref, `GET /admin/jobs` lists the jobs (admin role); `/status` adds
jobs by state and the queue, `/readyz` of an indexer checks the store and
`git` ≥ 2.45.

Repository URLs must be `https` or `ssh` on an `[indexing].hosts` host
(private addresses refused unless `allow_private_networks`); credentials
reach `git` as an `http.extraHeader` in its environment, never on its
command line.

**Webhooks** cut the latency polling leaves; they are hints, never the
truth. Each host with a secret in `[indexing].webhooks` gets `POST
/webhooks/github`, `/webhooks/gitlab` or `/webhooks/bitbucket` on the
indexer's main listener (a configured route whose secret is not set refuses
to start).

The handler answers within milliseconds and never waits on the network:

- A body over 25 MB is `413`;
- The signature is checked in constant time (GitHub `X-Hub-Signature-256`
  and Bitbucket `X-Hub-Signature`, HMAC-SHA256 of the body; GitLab's
  Standard Webhooks `webhook-signature` over `id.timestamp.body` with a
  `whsec_` signing token, or the legacy `X-Gitlab-Token`, accepted but
  flagged as weaker at start-up), else `401`;
- A delivery id seen in the last 24 h (100,000 ids) is `200 duplicate`;
- An event that changes nothing indexed or a repository not in `[[repo]]` is
  `202 ignored`;
- Anything else is `202 accepted` and a background task asks the host with
  `git ls-remote` what the named refs point to now and merges that into the
  job by compare-and-swap, then wakes the indexer's discovery.

Payload commits are never indexed as such, so duplicated, reordered or
truncated deliveries converge on the host's state and polling covers a
delivery that never came (GitHub sends none past 3 tags pushed at once,
GitLab none past 3 refs).

- Branch pushes set the default branch or a globbed branch (a deleted one
  leaves the job and the catalog),
- Tag pushes a globbed tag (tags never expire),
- Pull request openings and updates `pr/<n>` (from `refs/pull/<n>/head`,
  `refs/merge-requests/<n>/head` or, on Bitbucket, the source branch),
- Closings remove `pr/<n>` from the job and set its `closed_at`: the
  snapshot stays served until `[retention].pr_after_close` (7 days) and is
  then expired by the updater's garbage collection.

A delivery whose confirmation failed (an unreachable host or store) is
forgotten, so the host's redelivery is heard. `rueca status --store-url`
lists every ref with its kind, commit, age and `closed_at`.

## 5. The graph schema

**Node labels** produced by the alpha:

| Label | Produced from |
|---|---|
| `Repository`, `Folder`, `File` | the walk (every listed file, any language) |
| `Module` | TS `namespace` / `declare module`; Rust inline `mod m { … }` |
| `Class`, `Interface`, `Trait`, `Struct`, `Enum`, `TypeAlias` | class / interface / PHP trait / Go struct / C and C++ `struct` and `union` / enum / type declarations (`typedef`, `using`); Rust `struct` / `union` (`Struct`), `enum`, `trait` (`Interface`), `type`; C# `class` / `record` (`Class`), `struct` / `record struct` (`Struct`), `interface`, `enum`, `delegate` (`TypeAlias`) |
| `Function`, `Method` | functions, methods, arrow functions assigned to names, getters/setters; Go methods (`Server.Start`, attached to their type through the package) and interface methods; C/C++ prototypes and out-of-line bodies, function-like macros; Rust `impl` and trait items (`Type.method`, `Trait.method`), `macro_rules!`; C# methods, constructors, destructors, operators (`Method`) and local functions (`Function`) |
| `Package` | Go external test packages (`package x_test`), marking the module |
| `Field`, `Variable`, `Constant` | class fields, `self.x =` in `__init__`, PHP properties (`$email`, also promoted constructor parameters), module-level assignments (`UPPER_CASE` → `Constant`), PHP `const` / `define()` / enum cases; C# fields, properties, events, indexers and record parameters (`Field`), `const` fields and enum members (`Constant`) |
| `Test` | JS/TS `describe` / `it` / `test` blocks, Pest tests, GoogleTest `TEST*` and Catch2 `TEST_CASE` blocks (Python and PHPUnit tests are `Function` / `Method` / `Class` with `is_test: true`) |
| `Section` | Markdown headings, nested by `DEFINES` |
| `EnvVar` | canonical env vars `$env:NAME` (file-less) and env var providers (`.env` lines, compose / Kubernetes / GitHub Actions `env` entries, Dockerfile `ENV`) |
| `Key`, `Document` | structured-data keys at any depth (key path = local name), Laravel `config/*.php` keys, and documents of multi-document YAML streams |
| `Resource`, `Image` | deployable / infrastructure objects (Kubernetes objects, compose services, Terraform resources, data sources and modules) and container images (Dockerfile stages, compose `build`) |
| `Route`, `Variable` (data) | OpenAPI operations (`GET /users/{id}`); Terraform `var.x` / `local.x` and Dockerfile `ARG` |
| `Struct`, `Field`, `Function`, `Constant`, `Variable`, `Enum`, `TypeAlias` (SQL) | tables, views, dbt models and snapshots with their columns; functions, procedures, triggers, dbt macros, named queries; indexes; sequences and CTEs; enum and other types |
| `Interface`, `RpcMethod`, `Struct`, `Field`, `Enum`, `Constant` (proto) | `.proto` services (`helloworld.Greeter`), their `rpc`s (`helloworld.Greeter.SayHello`), messages and fields, enums and values |

Every symbol node carries: name, qualified name, file, span, language,
signature, docstring, `exported`, `is_test`. Canonical env vars have no
file, span or language.

**Edge kinds**:

- `CONTAINS`, `DEFINES`, `IMPORTS` (structural, 1.0; `IMPORTS` also File →
  Folder for directory imports);
- `CALLS`, `REFERENCES`, `INHERITS`, `IMPLEMENTS`, `DECORATES`, `THROWS`,
  `WRITES`, `TESTS` (resolved, with strategy and confidence).

`READS` (env var and config key reads by code and by config that reads env)
and `WRITES` from env var providers form the code ↔ config bridge;
`REFERENCES` also carries data pointers (`$ref`, aliases, `depends_on`,
Terraform traversals), and `INHERITS` YAML merges, compose `extends` and
Dockerfile `FROM <stage>`.

`OVERRIDES` come from Java, Kotlin and C++ overrides, Rust trait impls and
Go's implicit interfaces (heuristic). Go embedding (struct fields and
interfaces) and type aliases are `INHERITS`; Go `IMPLEMENTS` edges are
inferred (heuristic 0.5). Python, ECMAScript, PHP and Java reads of ordinary
names stay `REFERENCES`.

**Edge metadata**: `confidence` (0–1), `strategy`, and `evidence` (file +
span of the reference that produced it; absent for structural edges).
Strategies: `syntactic`, `scip`, `type_resolved`, `import_resolved`,
`same_module`, `unique_name`, `heuristic`, and `contract` (the code ↔
config bridge, and the HTTP / RPC contract edges `CALLS` and `IMPLEMENTS`
of §4.4 and §7).

## 6. How each tool uses the graph

All tools first pick the snapshots to read — one segment per indexed
root: the `repo` argument (one repository, a list, or `"*"`), else the
repository of an `id` argument, else (organization mode) every repository of
the organization's current generation the caller may see, the server's
`--root`, or the only indexed root — keep those the `ref` argument names (local mode: the working tree,
named by its branch), and, if they take a symbol, run the same **symbol
lookup**:

1. `id` → parse `repo@commit:path#local.name`, pick the snapshot of that
   repository whose commit (full, ≥ 7-digit prefix, 12-digit form with the
   overlay `+`) or ref the id names, and find that definition in that file;
   a commit that is no longer indexed resolves against the current snapshot,
   so ids survive re-indexing;
2. else `qualified_name` → exact match in the qualified-name index, then
   suffix match on a `.` / `:` / `/` / `\` boundary (`Session.send` finds
   `shop.http.Session.send`, `User::save` finds `App\Models\User::save`,
   `server.port` finds `config/app.yaml:server.port`), or after a key-path
   accessor (`["DATABASE_URL"]`); for Java and C/C++, an overload's
   parameter suffix is optional (`Parser.parse` finds every
   `Parser.parse(…)`);
3. else `name` → name index, optionally narrowed by `path`.

`Engine::respond_with` runs a call with per-call options: the caller's
`Visibility` (local mode too: a root of a repository the caller may not
read does not exist for that call, so it is never selected, listed or
named in an error; a default root it may not read is ignored) and a
cooperative deadline, checked when the snapshots are selected and inside
the loops below; once it has passed the call fails with
`DeadlineExceeded` ("deadline of 10s exceeded; narrow `repo` or lower
`limit`"). `Engine::respond` is `respond_with` with neither.

When several nodes match, the pick is deterministic (non-test, exported,
symbol before container, shorter qualified name, lower id) and the others
are returned as `candidates`. A name looked up in several snapshots keeps
the best match over all of them; the best match of each other snapshot is a
candidate.

| Tool | Reads | Graph traversal |
|---|---|---|
| `search_symbols` | tantivy symbol index → node table | none |
| `search_code` | trigram index → content packs → file → symbols | none (positional) |
| `get_symbol` | lookup → node table → adjacency | one hop: `DEFINES`, `INHERITS`/`IMPLEMENTS`, `CALLS` counts |
| `get_snippet` | lookup → node span → content packs | none |
| `trace` | lookup → adjacency + edge metadata | breadth-first, N hops |
| `get_file_outline` | file → symbols → `DEFINES` | containment tree |
| `list_contracts` | contract tables of the selected and visible snapshots | none (keys matched by bucket) |

### `search_symbols` — "where is the thing called…?" / "where is the code that…?"

Ranks definitions, not lines. The query is split with the same code-aware
tokenizer used at index time (`user by id` → `user`, `by`, `id`, and
`getUserById` → `get`, `user`, `by`, `id`, plus the whole identifier), then
BM25 runs over six fields with boosts: the symbol's **source text** (`body`)
×8, name ×4, qualified name ×3, signature ×1.5, path ×1, docstring ×0.5.
On top of that:

- **Exact and qualified matches**: the whole query equal to a name (×20) or
  qualified name (×10); a dotted part of the query (`Session.request`,
  `util:formatAmount`) equal to a qualified-name suffix (×20); two adjacent
  words (`session request`) equal to one (×10). So `Session.request` ranks
  that method above `session` and `Session`.
- **Name lookups vs descriptions**: a one-chunk query (`getUserById`) is a
  name lookup and the body only breaks ties (×0.25), so a definition is not
  outranked by its callers. A multi-word query (keywords, an error message,
  an issue) is matched against the code itself: a function whose body uses
  `redirect`, `location` and `header` is found even if its name says none of
  that. Words repeated in the query weigh more (`1 + ln count`).
- **Priors**: the score is multiplied by 0.5 for fields, variables and
  constants, and by 0.5 for tests (test functions, `describe`/`it` blocks,
  files under `test`/`tests`/`__tests__`/`spec` or named `test_*.py`,
  `*.spec.ts`, …), so code an agent navigates to comes first.

  Three more factors of 0.5 keep copies of code from crowding the code itself:

  - C/C++ **declarations without a body** (a prototype in `config.h` ranks
    below `parse_config`'s body in `config.c`; the segment marks them at
    index time),
  - Definitions in an **amalgamated copy** (a single header such as
    `single_include/nlohmann/json.hpp`, recognised because most of its
    definitions reappear, same name, signature and length, spread over many
    other files),
  - **Vendored** directories (`third_party`, `deps`, …).

  Demoted symbols are still listed — an exact name match still finds a
  prototype — they just come after the code they declare or copy.

Filters (`labels`, `language`) are exact terms; `path_glob` filters after
ranking.

Over several repositories there is **one ranking**: in an organization the
organization symbol index scores every repository with organization-wide
statistics (§4.6); locally indexed roots without an organization are scored
with BM25 statistics summed over the selected segments, which gives the same
scores. (RFC 0005 merged per-repository rankings by reciprocal rank fusion;
every repository's first hit then tied, and the right repository's answer
was lost among 21 — RFC 0006 §2.)

Default labels exclude `File`, `Folder`, `Module` and `Repository`, so
document sections are found alongside code (`install linux` →
`README.md:Install > Linux`); they also exclude structured-data `Key` and
`Document` nodes unless `language` is a data language, because a repository
has far more config keys than functions. Ties break by node id so pages are
stable.

**Hybrid and semantic modes** (RFC 0007, §10). When the repository was
indexed with `rueca index --embed`, the default `mode` is `hybrid`: the
BM25 top 100 above and the 100 symbols whose vectors are closest to the
query's (an exact scan under the same filters) are fused by a convex
combination of their normalized scores, times the same priors and routing
boost. A question in plain words (`where is the configuration file
parsed`) then finds `load_settings` though it shares none of them.
`semantic` ranks by the embedding alone, `lexical` is the ranking above,
unchanged.

### `search_code` — "where does this text appear?"

The only tool that reads file contents for matching. The pattern (literal or
regex) is parsed; required literals are extracted and turned into an AND/OR
query over trigram postings, which yields candidate files. Candidates are
decompressed from the content packs in path order and verified with the real
regex, stopping at `limit` or the scan budget (`truncated: true`). Patterns
with no usable literal scan every text file.

Each match is then **placed in the graph**: the file's symbols (sorted by
position) give the innermost definition containing that line, returned as
`symbol`. In the example, searching `self.send` returns line 5 of
`shop/http.py` with symbol `Session.request`; a match in a document is
placed in its section.

### `get_symbol` — "tell me about this symbol and its neighbourhood"

One hop around the node:

- `parent`: incoming `DEFINES` (the class or file that declares it);
- `children`: outgoing `DEFINES` (methods of a class);
- `bases`: outgoing `INHERITS` + `IMPLEMENTS`;
- `subtypes`: incoming `INHERITS` + `IMPLEMENTS`;
- `callers_count` / `callees_count`: distinct nodes across incoming /
  outgoing `CALLS`, so the agent can decide whether a `trace` is worth it;
- `readers_count` / `writers_count` (env vars and config keys only):
  distinct nodes across incoming `READS` / `WRITES` — "who reads it, does
  anything set it?".

### `get_snippet` — "show me the code"

Resolves the symbol to its file and span (or takes `path` + lines), fetches
the blob from the content packs, and returns those lines plus
`context_lines`, capped by `max_lines`. It serves the indexed version of the
file, which matches what the graph describes. For a Markdown `Section` the
span is the whole section, subsections included.

### `trace` — "who calls this, and what does it call?"

Breadth-first search from the root node over the in-adjacency (`callers`)
and/or out-adjacency (`callees`), level by level up to `depth`, following
only `edge_types` (default `CALLS`) and skipping edges below
`min_confidence`. Each direction keeps its own visited set, so a node
reachable both ways appears once per direction. Every traversed edge is
returned with its confidence, strategy and `call_site` (the evidence span).
`limit` caps nodes and sets `truncated`.

Which neighbours count:

- **Tests are left out by default.** In a well-tested project most callers
  of a function are tests (over half of them in a sample of `vuejs/core`
  functions), which would
  bury the code callers and eat the `limit`. They are counted in
  `tests_excluded`; `include_tests: true` brings them back, and following
  `TESTS` edges includes them automatically.
- **Code outside functions is reported where it lives.** A call at module
  level comes from the `File` node; one in a class body or a variable / field
  initializer comes from that `Class`, `Variable`, `Constant` or `Field`.
  These are real call sites (the code runs on import or construction), so
  they are kept and the label says what they are.
- **Calling a class is a constructor call**: the callee is the `Class`, and
  its `__init__` / `constructor` is listed as a callee too (confidence
  × 0.95).
- `labels` restricts reported *and traversed* neighbours, e.g.
  `["Function", "Method"]` for a callables-only call graph. The root is never
  filtered. Other edge kinds make `trace` a
general traversal: `["INHERITS"]` walks a class hierarchy, `["IMPORTS"]`
from a `File` node walks module dependencies (and, from a document, the
files it links to; `callers` gives the documents that link to a file),
`["TESTS"]` finds the tests that exercise a function.

### `get_file_outline` — "what is in this file?"

Takes the file's symbols (already sorted by position) and nests them by
`DEFINES` parent, falling back to span containment, children ordered by
line. No content is read; signatures come from the node table. For a
Markdown file the outline is its heading tree.

### `list_contracts` — "which endpoints exist, who calls them, what calls nothing?"

Reads the contract table of every selected snapshot (one row per route,
spec operation, RPC method or call, on its definition's node) and, to count
counterparts, the tables of every visible repository at the entry the call
reads. Rows are bucketed by kind and shape (HTTP: segment count; RPC: method
name) and matched with the key matcher of §4.4, so `matches` is the number
of providers a call reaches (code and spec) or of calls a route receives;
`side: "dangling"` keeps the calls with none. A flat list sorted by key,
paged by entry offset; nothing walks the graph. From an entry, `trace` (by
its `id`) follows the contract edges themselves.

### Responses: the envelope, grouping and the budget

The tools compute their results as before (the `format: "verbose"` alpha
shapes), and a last step (`rueca_query::compact`, RFC 0005) shapes them for
an agent:

- **Envelope.** `snapshots` lists the snapshots the answer touched (`repo`,
  `ref`, full `commit`, `overlay` when uncommitted changes were indexed, a
  host `url` template) — over an organization, only the repositories whose
  items are in the answer; items refer to a snapshot by index `s` but keep a
  fully pinned id `repo@commit12[+]:path#name`, valid on its own.
- **Structure instead of repetition.** Search results and matches are
  grouped by snapshot and file, so the path is written once per file; field
  names are short (`qn`, `sig`, `lines`); scores are left out unless asked
  for. `trace` lists each node once and edges as
  `[src, dst, kind, confidence, strategy, line]` over node indexes instead
  of two full ids per edge.
- **Text.** MCP text content (and `rueca query --text`) is a rendering of
  that JSON with one line per item and the local name of each symbol, which
  together with the header and the group path spells the id.
- **Several refs, once.** With a `ref` list, a symbol whose file blob is the
  same in two refs is one item `in` both (facts are per blob, so it is
  identical); a symbol whose own text (its span) differs between the refs,
  or that exists in one ref only, is marked `changed` — the unchanged code
  once, the difference highlighted; a symbol that only moved within a
  changed file is listed per version but not `changed`. `trace`
  returns the union of the walks from every version of the root.
- **Budget.** `budget_tokens` (default 2,000) bounds the text: the builder
  binary-searches the longest prefix of items whose rendering fits
  (`ceil(bytes / 4)` tokens), marks the response `truncated` and returns a
  `next_cursor` (an item offset, or the next line of a snippet).
  Smaller defaults (`search_symbols` 10, `search_code` 20, `trace` depth 1
  and 50 nodes) keep the first answer short; cursors fetch the rest.

Measured on `psf/requests`, `gin-gonic/gin` and `sindresorhus/ky` (text
content vs the alpha JSON, same arguments): `search_symbols` −64 to −70% at
the same limit (−83 to −85% with the new default limit), `trace` depth 1
−79 to −81%, `get_file_outline` −70 to −73%, `get_symbol` −20% (a long
docstring dominates) to −83% (a class with many children).

### Putting them together

The recommended agent loop, and why it is cheap:

1. `search_symbols` (with a data `language` for config keys; `search_code`
   for literals and error messages) to find candidates. Milliseconds, a few hundred tokens.
2. `get_symbol` to confirm the right one and see its neighbourhood size.
3. `get_snippet` to read only that code.
4. `trace` to follow callers / callees, filtering by `min_confidence`.

Each step returns ids that the next step accepts, so the agent navigates the
graph instead of reading whole files.

### Serving the tools over MCP

`rueca mcp` serves these tools through Rueca's own MCP layer in
`rueca-mcp`, written with the standard library only (no SDK, no async
runtime): JSON-RPC framing on stdio, the `initialize` lifecycle for
protocol versions 2024-11-05 to 2025-11-25, and the stateless 2026-07-28
lifecycle (`server/discover`, per-request `_meta`). Each `tools/call` makes
the same engine call as `rueca query`, on its own thread. The behaviour, the
versions and the transport seam for HTTP are specified in
[`docs/mcp-protocol.md`](mcp-protocol.md). `rueca serve` puts the same core
behind stateless HTTP for a service (§4.7).

## 7. Confidence: how to read an edge

| Confidence | Strategies | Meaning |
|---|---|---|
| 1.0 | `syntactic`, `import_resolved` (IMPORTS) | Structure or a resolved import. Certain. |
| 0.90–0.95 | `contract` | An env var or config key read resolved through a known namespace (the code ↔ config bridge). |
| 0.5–0.9 | `contract` | An HTTP / RPC call or handler matched to a route or spec operation by canonical key: 0.9 same key, 0.85 template, 0.7 method (or RPC service) wildcard, 0.5 ambiguous (§4.4, *Contracts*). |
| 0.85–0.95 | `type_resolved`, `import_resolved`, `same_module` | Resolved through scope, `self`, or an import. Wrong only with dynamic tricks (monkey-patching, `getattr`, re-assigned names). |
| 0.60 | `unique_name` | A bare name that matched the only compatible definition in the project. Usually right in small/medium code bases; can be wrong when a third-party symbol shadows it. |
| 0.50 | `heuristic` | Method call on an untyped receiver matched by name alone. Useful for exploration; verify before relying on it. |

Practical guidance for agents: use the default (all edges) to explore;
use `min_confidence: 0.6` to drop pure name guesses, `0.85` for
"resolved through code structure only".

Known gaps behind low-confidence or missing edges, in rough order of impact:

- **Receiver typing is file-local** (strategy 5): `x = Session();
  x.request()`, `const app = new Hono(); app.get()` and annotated
  parameters resolve, but a receiver whose type only another file knows —
  the result of a function or method declared elsewhere
  (`assertThat(x).isEqualTo(y)`, builder chains), a callback parameter
  typed by context (`app.use((c, next) => c.header())`), an element of a
  collection — resolves by name only (0.50) or not at all. This is now the
  largest source of misses.
- No call-graph knowledge of third-party code; calls into dependencies stop
  at the import.
- Java: receivers are not typed from fields inherited from a class in
  another file; overloads that differ only by class parameters (subtyping
  is not known) are linked together (× 0.8) unless an argument type matches
  one exactly; method references (`Text::upper`) are calls without arity.
- C#: receivers are typed in the file (and through declared return
  types, `$ret:`), not through properties of other types (`a.B.C()`) or
  generic arguments (`List<Foo>` elements); base classes and interfaces
  are told apart by the `I` + upper-case convention; extension methods are
  matched by receiver type name; source generators, reflection and
  `dynamic` are invisible.
- Python MRO is approximated depth-first (differs from C3 only for diamond
  inheritance).
- Dynamic dispatch, decorators that replace functions, `getattr`,
  dependency injection containers. In PHP: magic methods (`__call`,
  `__callStatic`, `__get`), Laravel facades and the service container,
  dynamic properties, `$this->$name()`, and properties declared only in a
  parent class in another file (no receiver type).
- Same-name definitions: a bare-name `search_symbols` lookup of `get` or
  `add_url_rule` ranks them by text only (shorter, denser matches first);
  nothing structural (base class, call count) breaks the tie yet.
- `search_symbols` ranks symbols, not files: a file is found through its
  best-matching definition. Module-level code that is not inside a
  definition is only reachable through `search_code`.
- C and C++ without a preprocessor:
  - Definitions generated by macros are invisible (only the calls in a
    macro's body are passed on to its users),
  - `#if` groups the grammar can take keep all their branches,
  - Files the grammars still cannot fully parse lose the definitions and
    references inside the broken region (about 3% of the C and 0.5% of the
    C++ files of the benchmark corpus, 3.4% of the C++ files with vendored
    GoogleTest, amalgamations and Objective-C headers included).

  Conditions are not evaluated with the project's `-D` flags. Overloads are
  chosen by argument count and by the types of literal, cast and
  local-variable arguments; overloads that differ only by template
  constraints are all linked; ADL, calls through function pointers and
  virtual dispatch are not followed.

The benchmark ([alpha results](bench/alpha-results.md)) measures how these
gaps show up on real repositories.

## 8. Determinism, incrementality, limits

- **Deterministic**: the same files produce the same graph, byte for byte
  in node/edge order (inputs are sorted; ties break by path and id). Tests
  shuffle inputs and compare serialized output.
- **Incremental where it matters**: extraction, the expensive part, is
  cached per blob; unchanged files are never re-parsed. Resolution and the
  segment are rebuilt per snapshot (tens to hundreds of milliseconds on
  medium repositories). File contents are stored once per blob across
  segments.
- **Bounded**: per-file budgets (2 MiB, 5 s parse, depth 512, 20 000
  references); files over budget are listed with a `skipped:*` status
  instead of failing the index.
- **Immutable**: a segment is never modified after it is written; re-indexing
  writes a new one and swaps the catalog entry atomically, so queries running
  during a re-index keep working. Adding vectors (§10) is the same move: a
  copy of the lexical segment plus the `vectors.*` components, under a new
  id, swapped in. An organization does the same with
  generations: one repository's part is replaced and a pointer swapped.

## 9. Where the code lives

| Step | Crate | Start reading at |
|---|---|---|
| Data model (labels, edge kinds, facts, ids) | `rueca-model` | `src/lib.rs`; `src/contract.rs` (contract keys and matching) |
| Language-pack contract, budgeted parsing | `rueca-extract` | `LanguagePack` (crate docs list the RFC 0003 hooks) |
| Python extraction, module names, imports | `rueca-lang-python` | crate docs, `queries/locals.scm` |
| TS/TSX/JS extraction, `oxc_resolver` | `rueca-lang-typescript` | crate docs, `src/resolve.rs` |
| Markdown sections and links (`pulldown-cmark`) | `rueca-lang-markdown` | crate docs, `src/links.rs` |
| Structured data, file kinds, data pointers | `rueca-lang-data` | crate docs (mapping tables), `src/emit.rs`, `src/kinds/` |
| PHP extraction, name resolution, Composer autoload | `rueca-lang-php` | crate docs, `src/names.rs`, `src/composer.rs` |
| Go extraction, receivers, `go.mod` module model | `rueca-lang-go` | crate docs, `src/locals.rs`, `src/modules.rs` |
| Java extraction, packages, Maven / Gradle source roots | `rueca-lang-java` | crate docs, `src/extract.rs`, `src/project.rs`, `queries/locals.scm` |
| C/C++ extraction, preprocessing (masking, conditionals, repairs), include directories | `rueca-lang-cpp` | crate docs, `src/extract.rs`, `src/preprocess.rs`, `src/mask.rs`, `src/cond.rs`, `src/repair.rs`, `src/includes.rs` |
| Rust extraction, receivers, macro arguments, Cargo module model | `rueca-lang-rust` | crate docs, `src/extract.rs`, `src/receivers.rs`, `src/macros.rs`, `src/modules.rs` |
| Kotlin extraction, receivers, smart casts, scope-function lambdas | `rueca-lang-kotlin` | crate docs, `src/extract.rs`, `src/refs.rs`, `src/locals.rs` |
| `.proto` services, RPC methods, messages (`protox-parse`) | `rueca-lang-proto` | crate docs, `src/extract.rs` |
| Shell functions, `source` paths, script runs, bats blocks, env bridge, parser repairs | `rueca-lang-shell` | crate docs, `src/extract.rs`, `src/paths.rs`, `src/repair.rs`, `queries/locals.scm` |
| C# extraction, namespaces, receivers, `#if` configurations, the .NET bridge | `rueca-lang-csharp` | crate docs, `src/extract.rs`, `src/refs.rs`, `src/bridge.rs`, `src/preproc.rs`, `queries/locals.scm` |
| SQL dialects, statements, definitions, references, dbt Jinja (`sqlparser`) | `rueca-lang-sql` | crate docs and README (dialect coverage), `src/dialect.rs`, `src/split.rs`, `src/ast.rs`, `src/scan.rs`, `src/prep.rs` |
| Walk, cache, snapshot identity | `rueca-index` | `index_worktree` |
| Resolution | `rueca-resolve` | crate docs (strategy table); `src/hooks.rs` (RFC 0003 hooks), `src/bridge.rs` (env vars, config keys, data pointers), `src/go.rs` (implicit interfaces), `src/rust.rs` (Rust modules, `impl` blocks, trait methods), `src/shell.rs` (sourced functions, script runs), `src/csharp.rs` (C# namespaces and usings, partial types, extension methods, return-type receivers, overload choice), `src/jvm.rs` (Kotlin imports by package, companions, extension functions, overloads), `src/sql.rs` (SQL names, migration order), `src/contracts.rs` (contract table and edges) |
| Segment, search, packs, catalog | `rueca-segment` | crate docs (format spec) |
| Organization index, generations, visibility | `rueca-segment` | `src/org.rs` (module docs) |
| Organization file, `index --org` | `rueca-index` | `src/org.rs` |
| Tools | `rueca-query` | `src/tools.rs` |
| MCP protocol layer, stdio / CLI | `rueca-mcp`, `rueca` | [`docs/mcp-protocol.md`](mcp-protocol.md), `RuecaServer::handle` (`src/protocol.rs`), `serve_stdio`, `src/main.rs` |
| Embedding presets, weights cache, llama.cpp runtime; `rueca models`, `rueca embed` | `rueca-embed`, `rueca` | crate docs, `src/presets.rs`, `src/backend/llama.rs`; `src/models.rs`, `src/embed.rs` |
| Reranker stage, endpoints, provider presets, `allow_remote` | `rueca-embed`, `rueca-query` | `src/rerank.rs`, `src/backend/rerank.rs`, `src/endpoint.rs`, `src/provider.rs`, `remote_gate` in `src/config.rs`; `rueca-query/src/rerank.rs` |

## 10. Embeddings (RFC 0007)

Semantic search ([RFC 0007](rfcs/0007-semantic-search.md)) is being built
in phases. Phase 0 added the runtime and a batch command; phase 1 adds
symbol vectors to the index (`rueca index --embed`, or `RUECA_EMBED=1`)
and the `hybrid` and `semantic` modes of `search_symbols` (*Indexing with
vectors* and *Hybrid search* below). It is opt-in: without `--embed` or
`RUECA_EMBED`, nothing downloads or embeds and every answer is lexical,
as before. Graph expansion, a centrality prior and the reranker (phase
2), organization scope and service mode (phase 3) are follow-ups.

**The CPU-first amendment** (RFC 0007 §18, 2026-12-26) is built in four
parts. Three are in; embedding in service mode is the fourth.

- *CPU-first runtime* (below): a thread budget with a core reserve and a
  lower priority for bulk embedding, queries embedded on the CPU, a
  progress record with an ETA, `retrieval.coverage`, and a first
  publication that keeps the vectors that exist.
- *Model registry* (below): encoder presets next to the Qwen3 family, a
  role and a tier per entry, the deployer's own models by environment,
  switching models without a lexical gap, `rueca vectors gc`, GPU
  backends by name.
- *Rerankers* and *Endpoints and providers* (below): an optional second
  stage that reorders the first candidates, an OpenAI-compatible server
  that embeds in place of the local runtime once a probe showed it holds
  the same weights, provider APIs, and the one switch, `allow_remote`,
  without which nothing leaves the process.

Still **planned, not built**: rerankers and endpoints, and embedding in
service mode.

**Crate.** `rueca-embed` owns presets, weights and the runtime behind two
traits: `Embedder` (`embed` of a batch of documents and queries into
L2-normalized vectors, `model_key`, `dims`, `meta`, `token_count`,
`kept_text`) and `Reranker` (`rerank(query, docs)` into one score per
document; *Rerankers* below).
`hashing::HashingEmbedder` is a deterministic bag-of-words embedder for
tests (no weights, keys from a fake model hash, optional query synonyms).

The runtime is llama.cpp through `llama-cpp-2` (pinned exactly), behind the
`embeddings` feature, on by default in `rueca-embed` and `rueca`: it builds
llama.cpp from source (CMake, a C/C++ compiler, libclang for the bindings),
uses Metal on Apple silicon, and `--no-default-features` builds a
lexical-only binary. `cuda` is an opt-in feature for service builds, and
`vulkan` one for source builds (*Model registry*).

**Presets.** A manifest compiled into the binary (`rueca models list`).
Every entry has a permissive license (RFC 0002 §2); the tier says what
the project measured, not what a deployer may use:

| Preset | File | Width | Pooling, query format | Size | Tier |
|---|---|---:|---|---:|---|
| `qwen3-0.6b-q8` | Qwen3-Embedding-0.6B, official `Q8_0` | 1024 (Matryoshka 32–1024) | last token, instruction | 639 MB | **default** ([decisions](decisions.md)) |
| `qwen3-0.6b-f16` | same, official `f16` | 1024 (32–1024) | as above | 1,198 MB | unmeasured; reference for rank overlap |
| `qwen3-4b-q4`, `qwen3-4b-q8` | Qwen3-Embedding-4B, official `Q4_K_M` / `Q8_0` | 2560 | as above | 2,497 / 4,280 MB | unmeasured; slow on a CPU |
| `qwen3-8b-q4`, `qwen3-8b-q8` | Qwen3-Embedding-8B, official `Q4_K_M` / `Q8_0` | 4096 | as above | 4,677 / 8,047 MB | unmeasured; slow on a CPU |
| `coderank-137m`, `coderank-137m-q8` | CodeRankEmbed (MIT; NomicBERT), `f16` / `Q8_0` converted by Rueca | 768 | `[CLS]`, prefix `Represent this query for searching relevant code: ` | 274 / 146 MB | measured |
| `granite-small-47m` | granite-embedding-small-english-r2 (Apache-2.0; ModernBERT), `f16` converted by Rueca | 384 | `[CLS]`, no prefix | 97 MB | measured |
| `minilm-l6-22m` | all-MiniLM-L6-v2 (Apache-2.0; BERT, 512 tokens), `f16` converted by Rueca | 384 | mean, no prefix | 46 MB | measured |
| `jina-v2-base-code-161m` | jina-embeddings-v2-base-code (Apache-2.0; JinaBERT), `Q8_0` published by `ggml-org` | 768 | mean, no prefix | 173 MB | measured |

Each preset pins the file's URL at an upstream revision, its sha256 and
size, the quantization, the width with its Matryoshka range, the context
(32,768 tokens for Qwen3, 8,192 for the encoders but MiniLM's 512), the
pooling and the query format.

- Qwen3 queries are `Instruct: {instruction}\nQuery:{query}` with the
  issue-shaped instruction ("Given a GitHub issue, retrieve the source code
  functions that must change to fix it", chosen by the phase 0 sweep;
  `--instruction` overrides it). Encoder queries get the preset's fixed
  prefix. Documents get no prefix in any preset.
- The encoders wrap every input in the tokenizer's `[CLS]` … `[SEP]`, and
  the budget holds both. Their width is fixed (no Matryoshka range).
- A model whose context is below the token budget of a document (512) is
  refused: it cannot embed Rueca's texts.

Another model is one more entry in `src/presets.rs`, or no code at all
(*Model registry*).

**Converting an encoder.** The CodeRankEmbed, granite and MiniLM files are
conversions made with llama.cpp's own converter at the commit `llama-cpp-2`
vendors (`d81235049384`), byte for byte reproducible. They are published
as release assets of
[`DevArKaDiA/rueca-models`](https://github.com/DevArKaDiA/rueca-models),
one immutable tag per file, each with its `.sha256` and the upstream
license and attribution (MIT for CodeRankEmbed, Apache-2.0 for granite and
MiniLM). `rueca models pull` downloads them like any other preset. That
repository's `convert.sh` rebuilds the four files and checks each sha256.
By hand, for one model, the steps are below; `rueca models import`
registers a file made this way without downloading it.

```sh
# nomic-ai/CodeRankEmbed at revision 3c4b60807d71f79b43f3c4363786d9493691f8b1
mkdir -p CodeRankEmbed/1_Pooling && cd CodeRankEmbed
for f in README.md config.json config_sentence_transformers.json modules.json sentence_bert_config.json \
    special_tokens_map.json tokenizer.json tokenizer_config.json vocab.txt 1_Pooling/config.json model.safetensors; do
  curl -sSfL -o $f https://huggingface.co/nomic-ai/CodeRankEmbed/resolve/3c4b60807d71f79b43f3c4363786d9493691f8b1/$f
done
cd ..
uv run --no-project --with torch --with transformers --with numpy --with sentencepiece --with safetensors \
  python llama.cpp/convert_hf_to_gguf.py CodeRankEmbed --outtype f16 --outfile CodeRankEmbed-F16.gguf
# 274,181,632 bytes, sha256 8017b5bca09c111b5264cd686274b361aa54213a10cdf307eced3a3a0940444c
# --outtype q8_0 --outfile CodeRankEmbed-Q8_0.gguf:
# 146,033,152 bytes, sha256 829cc983d0c54aec5705ee6a3cdf12f6f87db145300d88ec2145bc235d94be9a
rueca models import coderank-137m CodeRankEmbed-F16.gguf
rueca models import coderank-137m-q8 CodeRankEmbed-Q8_0.gguf
```

The same steps, with the model's own file list, give
`granite-embedding-small-english-r2-F16.gguf` (revision
`2ab6fa8ea2d674564defd37171ae19079b864b33`, 97,119,808 bytes, sha256
`1b258a4a…`) and `all-MiniLM-L6-v2-F16.gguf` (revision
`1110a243fdf4706b3f48f1d95db1a4f5529b4d41`, 46,226,848 bytes, sha256
`eead83d0…`); `rueca models list --json` has the full hashes. The
conversions matched `sentence-transformers` at cosine ≥ 0.99999 on Metal
and on the CPU when they were made ([decisions](decisions.md),
2026-11-17 and 2026-11-18).

**Weights cache.** Never in the binary:

```text
<models>/<preset>/<file>          the GGUF file
<models>/<preset>/<file>.sha256   its verified sha256
```

`<models>` is `$RUECA_MODEL_DIR` when set, else `<store>/models`
(`~/.cache/rueca/models` by default). `rueca models pull [PRESET]`
downloads to a temporary file, checks size and sha256, renames it into
place and writes the sidecar; a hand-placed file is hashed once on first
use. A missing file is an error naming the preset, the URL,
`rueca models pull` and `RUECA_MODEL_DIR`.

**Embedding.** Inputs are tokenized with the tokenizer inside the GGUF file
and cut to their budget, special tokens included: documents at the token
budget (`--max-tokens`, 512 by default, RFC 0007 §5.2), queries at their own
budget, 512 capped by the preset's context, whatever the documents' budget.
Qwen3 ends every input with `<|endoftext|>`, which last-token pooling reads.

Inputs are packed into batches of 512 tokens by default (`--batch`; every
input fits one micro-batch: 512 tokens keep the default model near 1.0 GB of
memory where 2,048 took 2.2 GB, for about 4% less throughput, measured in
phase 0), pooled, L2-normalized and, with `--dims`, truncated and
re-normalized.

The batch order is fixed by content: inputs are sorted by token length, then
BLAKE3 of the text, and results are returned in input order. Threads default
to the usable cores: the performance cores on Apple silicon (the efficiency
cores slow a CPU run down by half), the physical cores elsewhere, and never
more than the CPU affinity mask or a container's CPU quota allow. Bulk
embedding leaves a reserve (*CPU-first runtime*).

**Identity and audit** (RFC 0007 §5.4, §9).

- The *embed key* is BLAKE3 of the model file's sha256, the pooling, the
  document prefix, the text builder version and the token budget;
- The *vector key* adds the text;
- The *model key* adds the output width and the vector encoding to the embed
  key.

The query instruction and the query budget are in no key (no query vector is
stored), nor are the runtime, its version, the backend or the CPU level:
those go to the audit record that `rueca embed --info` prints without
loading the model (`model_sha256`, `quantization`, `dims`, `pooling`,
`token_budget`, `query_token_budget`, `runtime`, `runtime_version`,
`backend` = `metal` | `cpu` | `cuda` | `vulkan`, `cpu_level` = `neon` or the x86-64
psABI level, batch and micro-batch sizes, threads).

**Configuration.** `[retrieval] preset` in `<store>/rueca.toml` names the
preset `rueca embed` and `rueca models pull` use when none is given
(precedence: `--preset`, `RUECA_EMBED_MODEL`, `RUECA_EMBED_PRESET`, the
file, `qwen3-0.6b-q8`).

**Commands.**

```sh
rueca index . --embed                 # index with symbol vectors (default preset)
rueca models list                     # the catalogue: role, tier, CPU tokens/s, status, what the cache holds
rueca models pull qwen3-0.6b-q8       # download and verify
rueca models import minilm-l6-22m all-MiniLM-L6-v2-F16.gguf   # register a local copy (checked against the pinned sha256)
rueca models path qwen3-0.6b-q8       # where the file lives
rueca models rm qwen3-0.6b-f16
rueca models import qwen3-reranker-0.6b-q8 Qwen3-Reranker-0.6B-Q8_0.gguf   # the reranker's conversion (*Rerankers*)
rueca vectors gc --dry-run            # vector cache directories no snapshot uses
rueca embed --info                    # the audit record of the default preset (no model load; load_ms: null)
rueca embed --text "where is login handled?" --query
rueca embed --input in.jsonl --output out.jsonl          # {"id","text","query"} → {"id","vector"}
rueca embed --input in.jsonl --output out.f32 --format f32le --dims 256   # raw rows + out.f32.ids
rueca embed --bench --n 2000 --tokens 200 --runs 3 [--cpu]               # tokens/s and texts/s as JSON
```

`--preset` (or `RUECA_EMBED_PRESET`), `--max-tokens`, `--batch`,
`--threads` and `--cpu` apply to every form. Output keeps input order.
Errors print `rueca: …` on stderr and exit with status 1. The bench's
`vector` arm calls `rueca embed` (`bench/README.md`, *Vector arm*).

**Indexing with vectors.** Off unless enabled (*Enabling it*, below):
`rueca index --embed[=PRESET]`, or `RUECA_EMBED=1 rueca index`, runs a
vectors pass after resolution:

1. **Units.** Every `Function`, `Method`, `Test`, `Class`, `Struct`,
   `Interface`, `Trait`, `Enum` and Markdown `Section` with a file gets one
   vector; fields, variables, constants, type aliases, configuration keys,
   contracts and containers do not (RFC 0007 §5.1).
2. **Canonical text** (text builder version 1, the bench vector arm's
   format):

   ```text
   <language> <label> <qualified name>
   path: <repository-relative path>
   <signature>
   <doc comment>
   <body head>
   ```

   The signature is the declaration header scanned from the source (to the
   `:` closing a Python header, else to the first `{` outside brackets,
   lines joined by one space); the doc is the extracted docstring, else the
   comment lines right above the definition; the body is the rest of the
   span, dedented, without blank lines or the closing `}`. Types list their
   members' signatures instead of their body, so a method edit does not
   re-embed its class; sections are their text. Empty parts are left out
   and the text is cut to `max_tokens × 4` characters (512 tokens → 2,048
   characters; the model then cuts at 512 real tokens — a tokenizer-based
   cut in the builder is a follow-up).
3. **Cache lookup.** Each text's *vector key* is BLAKE3(embed key ‖ text);
   the store vector cache answers which are already embedded.
4. **Publication.** If every key hits (a re-index after a small change, a
   second worktree, another repository with the same files), the segment is
   written once with its vectors and the model is never loaded.

   Otherwise:

   - A first segment is published and registered. On a cold embed (the
     snapshot it replaces had no vectors) it is lexical, and queries are
     lexical meanwhile. When the replaced snapshot had vectors of the same
     model, it carries the cached vectors of the unchanged symbols and
     lists the others in `vectors.missing`: queries stay hybrid
     (*CPU-first runtime*). When it had vectors of **another** model, it
     carries those (*Model registry*, switching);
   - The misses are embedded in batches of 256 texts in key order (each
     batch appended to the cache as it finishes, so an interrupted run
     resumes);
   - The snapshot is published again: the bundle's components copied byte
     for byte, `meta` with a new segment id, plus the `vectors.*`
     components; the catalog entry is swapped to it and the first file
     deleted.

   Copying beats appending to the file: a published segment is never
   modified (readers map it), and the copy of a 20 MB bundle costs tens of
   milliseconds next to minutes of embedding.

`IndexReport.vectors` (and the `vectors:` line of `rueca index`) gives the
units, how many were cached and embedded, tokens, time, the number of
publications and how many vectors the first one kept; progress is one line
rewritten in place on a terminal and an `info` log line per batch
elsewhere (*CPU-first runtime*).
An enabled run is an explicit request: missing weights are an error naming
`rueca models pull`, raised before anything is published; nothing is
downloaded (`rueca models pull` is the only command that downloads).
`rueca index --ref` embeds the same way (a lexical ref snapshot at the same
commit is indexed again when vectors are asked for); `rueca index --org`,
the MCP server's auto-index and service mode stay lexical for now.

**Segment vectors.** `vectors.meta` (JSON: the audit record above plus
`dims`, `rows`, `encoding: "i8"`, the segment's model key and the embedded
labels), `vectors.nodes` (`[u32]`, ascending), `vectors.keys` (`[[u8; 32]]`),
`vectors.scale` (`[f32]`) and `vectors.data` (`[i8; rows × dims]`); a
partly covered segment adds `vectors.missing` (`[u32]`, ascending: the
nodes that can have a vector and have none yet), which a fully covered one
never has. The
cache keeps the model's full width; the segment stores `dims` components
(`[retrieval] dims`, default the full width): truncated, re-normalized
(Matryoshka) and quantized with one scale per row (`max |x| / 127`), so a
new width re-quantizes from the cache without embedding anything.

**Store vector cache.** `<store>/vectors/<embed key>/` (or
`$RUECA_VECTOR_DIR`, shared across stores): `meta.json` (width, `f16`) and
256 shards by the first byte of the key, each a pair of append-only files,
`<xx>.keys` (32-byte keys) and `<xx>.f16` (rows). Writers lock the shard's
`.keys` file (`flock`), skip keys already present, append and fsync the
rows, then the keys; readers take no lock and count the complete entries
(`min(keys, rows)`), so indexers of several repositories can share one
store. A shard whose lengths disagree (a crash between the two appends) is
truncated to its complete entries by the next writer. Entries are never
removed yet (like content packs).

**Hybrid search.** `search_symbols` gains `mode`:

| Snapshot has vectors | Model loads | `mode` | Ranking |
|---|---|---|---|
| yes | yes | absent or `hybrid` | hybrid (`retrieval.mode: "hybrid"`) |
| yes | yes | `semantic` | dense only |
| yes | no (weights missing, model differs) | absent | lexical, with `retrieval.warnings` |
| yes | no | `hybrid` / `semantic` | error naming `rueca models pull` |
| no | — | absent | lexical |
| no | — | `hybrid` / `semantic` | error naming `rueca index --embed` |
| any | — | `lexical` | lexical, unchanged |

The query model is the one recorded in the segment's `vectors.meta` (preset,
token budget, text builder version; its embed key is checked), not the
configured preset; it is loaded once per process (a `rueca query` process
pays it on every call, about 0.25 s per query including the load for the
default model on an M1 Pro; the MCP server once) and never downloaded:
absent weights make the call lexical, with a warning.

The query is embedded with the preset's instruction, truncated to each
segment's width. Candidates are the BM25 top N (today's ranking; its raw
score is recovered by dividing out the prior and routing boost) and the
dense top N of an exhaustive int8 scan of each selected snapshot under the
same label, language, `path_glob` and scope filters (N = 100, at least the
requested page).

Every candidate with a vector gets its cosine, rescored from the cache's f16
rows when the cache is there. Then

```text
s = (α · b̂ + (1 − α) · d̂) · prior · route
```

with `b̂`, `d̂` min-max normalized over each list's top N (a list of equal
scores normalizes to 1; BM25 is 0 outside its top N, a cosine below the
dense list's range 0) and α = 0.5 (the owner's defaults: convex combination,
min-max, α 0.5, N 100; [decisions](decisions.md)).

A snapshot without vectors for the model (an organization member indexed
without `--embed`) is scored `b̂ · prior · route` and listed in
`retrieval.lexical`; `semantic` leaves it out with a warning. Ties break by
(snapshot, node), so pages are exact.

Knobs: `RUECA_FUSION_ALPHA`, `RUECA_FUSION_N`, `RUECA_FUSION_NORM`
(`minmax`, or `theoretical`: RFC 0007 §7.2's division by the theoretical
minimum), over `[retrieval]` in the store's `rueca.toml`.

**Search: an exhaustive scan.** The dense list is an exact scan of every row
(an f32 query against int8 rows with a per-row scale), parallel across
snapshots, with no index to build: segments stay immutable and nothing is
rebuilt when one is published.

A benchmark outside the repository (synthetic clustered 1,024-dimension
vectors, 200 queries, top 10, M1 Pro) measured the scan at 0.26 ms for 10k
vectors, 1.3 ms for 100k and 8.3 ms for 1M, exact (recall 0.99 against f32);
HNSW (`usearch`, f16) answered in 0.15 / 0.36 / 0.6–0.8 ms but with recall
0.61–0.81 at 1M and a 16-minute build, and `hnsw_rs` took 137 s to build
100k.

Embedding the query (about 40 ms) dominates either way, so HNSW is deferred
to organizations of several million vectors in service mode (RFC 0007 §6.4).

**CPU-first runtime** (RFC 0007 §18.2–§18.4). A CPU is the reference
backend: every build embeds and answers on one, and a GPU only speeds bulk
indexing up.

*Thread budget* (`rueca_embed::budget`). `usable` is the smaller of the
performance cores (Apple silicon; physical cores elsewhere) and
`std::thread::available_parallelism()`, which follows the CPU affinity mask
and, on Linux, the cgroup CPU quota: a container limited to 4 CPUs on a
64-core host counts 4. Bulk embedding uses `max(1, usable − reserve)`
threads:

| Who embeds | Reserve | Niceness added |
|---|---:|---:|
| `rueca index --embed` | 1 | 10 |
| `rueca mcp` (auto-index; it does not embed yet) | 2 | 10 |
| `rueca serve --role indexer` (it does not embed yet) | 1 | 10 |
| `rueca serve --role all` | 2 | 10 |
| `rueca embed` (a measurement tool) | 0 | 0 |

| Variable | `[retrieval]` key | Meaning |
|---|---|---|
| `RUECA_EMBED_THREADS` | `threads` | Bulk threads, used as given: the reserve is not subtracted, and a count above `usable` warns |
| `RUECA_EMBED_RESERVE_CORES` | `reserve_cores` | The reserve |
| `RUECA_EMBED_NICE` | `nice` | Niceness added to the bulk process (0–19; 0 leaves it alone) |
| `RUECA_EMBED_BACKEND` | `backend` | `auto` (the build's GPU when it initializes, else the CPU), `cpu`, or a GPU by name: `metal`, `cuda`, `vulkan` (*Model registry*) |
| `RUECA_EMBED_QUERY_THREADS` | `query_threads` | Threads of the query-time embedder, default `min(4, usable)` |
| `RUECA_EMBED_QUERY_BACKEND` | `query_backend` | `cpu` (default) or `auto` |

A command-line argument wins over the environment, the environment over
the file. An invalid value is an error before anything is indexed. In
`rueca serve --role all` the same reserve applies to the rest of indexing:
`[indexing] threads = 0` means `usable − reserve` worker threads there,
every core in `--role indexer`.

*Isolation of the query path.* Three mechanisms:

1. Bulk embedding is its own process (`rueca index`). One embedder
   serializes its calls, so in one process a question would wait for a
   batch of 256 texts.
2. That process lowers its priority (`setpriority`, once, before the model
   loads) so a query thread that needs a core gets it. On macOS only
   niceness is used: a utility QoS class cuts CPU throughput by 80% and a
   background class confines the threads to the efficiency cores
   ([decisions](decisions.md), 2026-12-27).
3. The query embedder runs on the CPU with its own few threads, at normal
   priority, whatever embedded the documents: keys exclude the backend, so
   Metal vectors are searched with a CPU query vector.

*Resuming.* A batch of 256 texts is durable once appended (fsync) and its
key is BLAKE3(embed key ‖ text), so a second run, or two runs at once,
write the same keys and skip those present. A crash, `SIGKILL` or power
loss costs at most the batch in flight. `SIGINT` and `SIGTERM` during the
pass finish the batch, mark the progress record `interrupted` and exit with
status 130 (a second signal, or one outside the pass, ends the process at
once). Resuming is running the same command: the lexical index is repeated
(the facts cache makes it cheap) and only the misses are embedded.

*Progress record.* `<store>/progress/embed-<entry>.json`, one per catalog
entry (`<entry>` = 16 hex digits of BLAKE3 of the entry's root), replaced
atomically after every batch:

```json
{"format": 1, "state": "running", "root": "/src/app",
 "preset": "qwen3-0.6b-q8", "model_key": "3f9a1c2b…", "backend": "cpu",
 "threads": 9,
 "units": {"total": 93210, "cached": 1024, "embedded": 4096},
 "tokens": {"done": 812330, "remaining_est": 17650000},
 "rate": {"tokens_per_s": 1180.4, "window_s": 300},
 "eta_s": 14950, "started_at": 1798243200, "updated_at": 1798243890,
 "pid": 48211}
```

- `state` is `running`, `interrupted`, `failed` (with `error`) or `done`. A
  `running` record older than 10 minutes whose process is gone reads as
  `interrupted`. Indexing the root without `--embed` removes the record.
- The rate is an exponentially weighted mean of tokens/s per batch (weight
  `1 − exp(−Δt / 5 min)`) over the time spent embedding only: not the model
  load, not the cache lookup.
- Remaining tokens are estimated: characters left ÷ the characters per
  token seen so far (3.5 before the first batch), each text capped at the
  token budget. Batches are in key order, which is hash order, so the
  batches done are a uniform sample of the whole.
- `eta_s` = remaining tokens ÷ rate, `null` until 3 batches or 60 s. It
  assumes the current rate holds and covers this snapshot's pass only.

Where it shows: one line rewritten in place on a terminal (`vectors: 5,120
/ 93,210 symbols (5.5%) · 1,180 tok/s · 9 threads cpu · ETA 4 h 09 min`);
`coverage`, `tokens_per_sec` and `eta_s` on the `info` line per batch
elsewhere; the `VECTORS` column of `rueca status` (`preset 5.5% (ETA 4 h 09
min)`, `preset 5.5% interrupted`, `… failed`) and `vectors.embedding` of
`rueca status --json` (the record, with `state` and `eta_s` as they read
now and `coverage`); `retrieval.coverage` and `retrieval.eta_s` in
`search_symbols` answers. `rueca serve`'s `/status` and metrics come with
embedding in service mode.

*Publication keeps the vectors that exist.* A segment published while some
symbols are still being embedded carries `vectors.missing`. At query time:

- A missing symbol is scored `b̂ · prior · route`, the rule a snapshot
  without vectors gets, applied per symbol; symbols that cannot have a
  vector (fields, constants, …) are fused as before.
- `retrieval.coverage` = symbols with a vector ÷ symbols that can have one,
  over the selected snapshots embedding is enabled for (those whose
  vectors the answer uses, and those with a progress record that is not
  `done`); omitted when complete, never rounded up to 1.
- `retrieval.eta_s` is the longest ETA among them, read from the local
  progress records.
- A cold embed (the replaced snapshot had no vectors of the model, an
  interrupted first embed included) still publishes a lexical segment
  first; its answers are `{"mode": "lexical", "coverage": …, "eta_s": …}`.

**Model registry** (RFC 0007 §18.5). The project does not pick the
deployer's quality: it ships a catalogue, measures what it ships, gates
only its default, and takes any compatible file.

*Catalogue* (`rueca_embed::registry`). The process's catalogue is the
manifest plus the custom entries its environment declares. Each entry has
a **role** (`embedder`; `reranker` can be declared, and choosing one as
the embedder is an error until the reranker stage exists) and a **tier**:
`default` (the one preset with quality gates), `measured` (bench rows
published in the [decisions log](decisions.md)) or `unmeasured`.

*Custom models.* Two forms, both resolved when the process starts:

| Variable | Meaning |
|---|---|
| `RUECA_EMBED_MODEL` | The embedder in use, in place of `RUECA_EMBED_PRESET`: the path of a GGUF file, or an `https://` URL |
| `RUECA_EMBED_MODEL_SHA256` | Its sha256: required for a URL, checked for a path |
| `RUECA_EMBED_INSTRUCTION` | Query format `Instruct: {instruction}\nQuery:{query}` |
| `RUECA_EMBED_QUERY_PREFIX` | A fixed query prefix instead |
| `RUECA_EMBED_DOCUMENT_PREFIX` | What every document starts with (it is in the embed key) |
| `RUECA_EMBED_POOLING` | `last`, `cls` or `mean`, when the GGUF declares none |
| `RUECA_MODELS_FILE` | A TOML file of `[[model]]` entries, each chosen by name |

```toml
[[model]]
name = "acme-code-embed"        # used as custom:acme-code-embed
role = "embedder"               # or "reranker"
url = "https://models.acme.internal/acme-code-embed-q8.gguf"
sha256 = "…"                    # required with `url`
# path = "/models/acme.gguf"    # instead of `url`: used in place
dims = 768
pooling = "cls"                 # last | cls | mean
query_prefix = "Represent this query for searching relevant code: "
license = "Apache-2.0"
```

- The model of `RUECA_EMBED_MODEL` is named `custom:<file stem>`.
- **Metadata comes from the file.** `rueca_embed::gguf` reads the GGUF
  header without the runtime: `general.architecture`, then
  `<arch>.embedding_length` (the width), `<arch>.context_length` and
  `<arch>.pooling_type`. A declared `dims` or `pooling` that differs from
  the file's is an error; a file that declares no pooling needs one.
- **A local file is used where it is**, never copied. Its sha256 is
  computed once and recorded next to it (`<file>.rueca-sha256`, with the
  size and modification time it was computed for); a read-only directory
  means it is hashed on every start.
- **A URL is downloaded only by `rueca models pull`**, into
  `<models>/custom-<name>/`, and verified. Until then the entry can be
  listed and pulled, and using it names the pull.
- A custom entry is `unmeasured`: the project publishes no number for it
  and sets no floor.
- The query side needs the same declaration: a segment embedded with
  `custom:x` is searched by a process that knows `custom:x`. One that
  does not answers lexically with a warning naming the variables; one
  that knows it under other weights is refused by the embed key.

*Validation.* Each of these is an error that names the variable, raised by
`rueca index --embed` before anything is published and by `rueca serve`
when it starts:

- an unknown preset (the names are listed), or one that is not an embedder;
- `RUECA_EMBED_PRESET` (or `RUECA_EMBED=<preset>`) together with
  `RUECA_EMBED_MODEL`, or a prefix variable without it;
- a custom file that is missing or not a GGUF file, whose sha256 differs,
  whose width differs from `dims`, that declares no pooling, or whose
  context is below the token budget;
- a models file that cannot be read or parsed, with an unknown field, two
  entries of one name, or an entry with both or neither of `url` and
  `path`. What is wrong with one entry's weights is reported when that
  entry is chosen, so a stale entry does not break the others;
- `RUECA_EMBED_BACKEND` naming a backend the build lacks (the message
  names the Cargo feature), or `RUECA_EMBED_SWITCH_COVERAGE` outside
  0..=1.

A run that does not embed looks at none of it.

*Backends by name.* `RUECA_EMBED_BACKEND` = `auto` | `cpu` | `metal` |
`cuda` | `vulkan`. `auto` uses the build's GPU backend when it
initializes and the CPU otherwise. A name insists: `metal` exists in
every Apple silicon build, `cuda` and `vulkan` are Cargo features (`cargo
install rueca --features cuda`), and a named backend that does not
initialize is an error when the model loads instead of a silent CPU run.
Vulkan is a source-build feature only: it needs the Vulkan SDK to build
and the loader to run, no release binary has it, and nobody has checked
its vectors against the reference yet. Queries stay on the CPU either way
(`RUECA_EMBED_QUERY_BACKEND`).

*Switching models.* Two models never share a cache directory or a
segment: their embed keys differ (§5.4 of the RFC). What switching adds is
answers during the switch.

1. The **target** is the configured model; the **serving** model is the
   one in the registered segment's `vectors.meta`.
2. When they differ, the first publication carries the serving model's
   vectors for the symbols that still exist, read back from that model's
   cache directory by recomputing their keys (the canonical text under
   the serving embed key). Nothing is embedded with the serving model:
   symbols added since are listed in `vectors.missing` and rank by the
   lexical-only rule.
3. The target's misses are embedded into the target's directory, in
   batches, resumably. The progress record names both models (`serving`).
4. When the target's coverage reaches `RUECA_EMBED_SWITCH_COVERAGE` (1.0:
   complete) the segment is republished with the target's vectors. Below
   1.0 it is published at the threshold, partly covered, and again when
   complete; that applies to a cold index too.
5. A segment has one `vectors.meta`, so it never holds two model keys; a
   test checks every publication of a switch.

| Replaced snapshot | First publication | Then |
|---|---|---|
| no vectors | lexical | the target, when complete (or at the threshold) |
| the target's vectors | the target's cached vectors, the rest missing | the target, complete |
| another model's vectors | that model's cached vectors, the rest missing | the target, when complete (or at the threshold) |
| another model's, its cache directory gone or built by another text version | lexical | the target, when complete |

What an operator sees: `rueca index` prints `switched from <preset>`;
`rueca status` shows `qwen3-0.6b-q8 98.9% → coderank-137m 41.0% (ETA 22
min)`; answers carry `retrieval.switch` ([tools](tools.md)).

*Organizations switch together.* An organization has one model: an answer
that fused two would rank one member's cosines against another's.
`rueca index --org FILE --embed` therefore runs in two steps: every
member is indexed with the flip **held** (its vectors go to the cache and
it keeps publishing what it served), then the held members are
republished, which embeds nothing, and the organization layer is updated
once, so one generation replaces every member's segment. A failure in the
first step flips nothing. Indexing one member on its own (`--org FILE PATH
--embed`, or a plain `rueca index PATH --embed` of a member) holds its
flip while another member serves another model, and says so. Ref
snapshots of an organization stay lexical.

*Garbage collection.* `rueca vectors gc` deletes the cache directories
nothing uses. A directory is kept while a segment in the store has its
vectors (every segment file is read, registered or not: an organization
generation may pin one the catalog replaced) or a progress record names
it (the target of a switch, which no segment has yet); and, unreferenced,
for a grace period after its last write (24 h; `--grace 0` deletes at
once), so switching back within a day costs nothing. Under
`RUECA_VECTOR_DIR`, which other stores may share, only a directory named
with `--key` is deleted. `--dry-run` reports.

**Rerankers** (RFC 0007 §7.5). A second stage, **off by default in
every mode**: `RUECA_RERANK=1` (or `[retrieval] rerank = true`) turns it
on for a process that answers queries (`rueca mcp`, `rueca query`, `rueca
serve`). The first stage answers from the top, a cross-encoder reads the
query with each of the first K candidates, and those K take its order.

| Variable (`[retrieval]` key) | Meaning | Default |
|---|---|---|
| `RUECA_RERANK` (`rerank`) | Turns the stage on: `1` / `true` / `on` / `yes`, or a reranker preset name | off |
| `RUECA_RERANK_PRESET` (`rerank_preset`) | The reranker (does not turn the stage on) | the first reranker of the catalogue whose weights are in the cache |
| `RUECA_RERANK_K` (`rerank_k`) | Candidates it scores, 1–200 | 50 |

- **It is the deployer's.** `search_symbols` takes no argument for it: a
  caller cannot spend seconds of a CPU the deployer did not grant. With
  the stage off nothing of it runs, no model is loaded, and answers are
  the first stage's byte for byte (`off_by_default_and_byte_equal`, and
  202 `rueca query` calls compared between `main` and this code).
- **Every mode.** `lexical`, `hybrid` and `semantic` rankings are
  reranked alike; `retrieval.mode` still names the first stage, and
  `retrieval.reranker` = `{"model", "k"}` says that the stage ran.
- **Candidate text**: the symbol's canonical text (the text its vector
  embeds, `rueca_segment::canonical`) cut to 256 tokens, rebuilt from the
  content packs at query time (`Segment::canonical_texts`).
- **Final order**: the reranker's for the first K (ties keep the
  first-stage order), the first stage's below. A reranked candidate's
  score is the reranker's relevance `p ∈ [0, 1]`; a candidate below K
  keeps its first-stage score scaled under half the lowest reranked `p`,
  so scores stay monotone with the order. Paging reads that one ranking.
- **Where it runs**: on the query budget (*CPU-first runtime*), the CPU
  with `min(4, usable cores)` threads unless
  `RUECA_EMBED_QUERY_BACKEND=auto` and `RUECA_EMBED_QUERY_THREADS` say
  otherwise. It is loaded once per process, on the first reranked call.
- **When it cannot run** (no weights, a setting out of range, a preset
  that is an embedder, a runtime failure), the first-stage order is kept
  and `retrieval.warnings` says why; a failed load is remembered for the
  process. The stage checks the call's deadline before it starts and is
  not interrupted once started.

*The model.* `qwen3-reranker-0.6b-q8` is Qwen3-Reranker-0.6B (Apache-2.0),
a causal language model asked whether a document meets a query; its score
is `softmax(logit("yes"), logit("no"))[yes]` after the model card's chat
prompt. llama.cpp's converter keeps the `yes` and `no` rows of the output
head as a two-way classifier and sets rank pooling, so a pooled read is
`[p(yes), p(no)]` (`rueca_embed::backend::rerank`). Per call the shared
prefix (system turn, instruction, query, `<Document>:`) is decoded once;
each chunk of documents copies its KV cells and decodes only its own
tokens. Against `transformers` in float32 on 6 queries × 5 code documents
every ranking is equal and the probabilities agree (Pearson r > 0.98 on
log-odds; `cargo test -p rueca-embed --test rerank` with
`RUECA_EMBED_TESTS=1`).

The file is a Rueca conversion that is **not published yet**: the preset
is `unavailable`, `rueca models pull` says so, and a local conversion is
registered with `rueca models import`, which checks the pinned sha256. It
is reproducible (two runs, the same file):

```sh
# llama.cpp at the commit llama-cpp-2 0.1.161 vendors (converter only)
git init llama.cpp && cd llama.cpp
git remote add origin https://github.com/ggml-org/llama.cpp.git
git sparse-checkout set --no-cone /convert_hf_to_gguf.py /conversion/ /gguf-py/
git fetch --depth 1 --filter=blob:none origin d81235049384534c167caea52b85a694f6103d14 && git checkout FETCH_HEAD
cd ..
# Qwen/Qwen3-Reranker-0.6B at revision e61197ed45024b0ed8a2d74b80b4d909f1255473 (README.md included)
mkdir Qwen3-Reranker-0.6B && cd Qwen3-Reranker-0.6B
for f in README.md config.json generation_config.json merges.txt tokenizer.json tokenizer_config.json vocab.json model.safetensors; do
  curl -sSfLO https://huggingface.co/Qwen/Qwen3-Reranker-0.6B/resolve/e61197ed45024b0ed8a2d74b80b4d909f1255473/$f
done
cd ..
uv run --no-project --with torch --with transformers --with numpy --with sentencepiece --with safetensors \
  python llama.cpp/convert_hf_to_gguf.py Qwen3-Reranker-0.6B --outtype q8_0 --outfile Qwen3-Reranker-0.6B-Q8_0.gguf
# 639,153,376 bytes, sha256 def2f55d8729597c9456a441f9cc7781bbbbc1ac5ce8592a404a7575e30dd81e
rueca models import qwen3-reranker-0.6b-q8 Qwen3-Reranker-0.6B-Q8_0.gguf
```

A reranker of your own is a `[[model]]` entry of `RUECA_MODELS_FILE` with
`role = "reranker"`, chosen with `RUECA_RERANK_PRESET=custom:<name>`. The
runtime reads Qwen3-Reranker's format: a GGUF with the two-way classifier
head the converter writes (the 4B and 8B convert the same way). Another
architecture is served through an endpoint (below).

*What it costs and what it gives* (`docs/decisions.md`, 2027-01-01).
On the S1 calibration split (193 instances, File Acc@5 / Function
Acc@10), with the default embedder:

| Ranking | issue text | keywords |
|---|---:|---:|
| Rueca lexical | 77.7 / 64.1 | 75.1 / 52.7 |
| lexical, reranked (K 50) | 79.8 / 66.5 | 76.7 / 55.1 |
| hybrid `qwen3-0.6b-q8` | 82.9 / 70.1 | 75.6 / 55.1 |
| hybrid, reranked (K 50) | 83.4 / 70.1 | 74.1 / 56.9 |
| hybrid, reranked (K 20) | 83.4 / 70.7 | 75.1 / 56.9 |

- **Over hybrid search this reranker changes nothing that can be told
  from zero** (Function Acc@10 +0.0 on the issue text, interval −3.0 …
  +3.0), and it orders the first results a little worse (file MRR 70.1 →
  67.2). Over the lexical ranking it adds +2.4 to Function Acc@10
  (+0.6 … +4.8), and stays below hybrid search without it.
- **The gate of RFC 0007 §7.5 does not hold** (Function Acc@10 +3 points
  with File Acc@5 down by at most one instance), so **the project does
  not recommend turning the stage on with this model**. The stage is
  there for a stronger reranker: a converted 4B as a custom model, or an
  endpoint.
- **A reranked call costs seconds.** On an M4 Pro, warm server, K 50:

  | Reranker runs on | hybrid, reranked p50 / p95 | stage off |
  |---|---:|---:|
  | CPU, 4 threads (the default) | 9.4 / 12.6 s | 65 / 80 ms |
  | CPU, 9 threads | 4.5 / 5.7 s | 41 / 43 ms |
  | CPU, 4 threads, K 20 | 3.5 / 4.7 s | 59 / 64 ms |
  | Metal | 1.5 / 1.9 s | 44 / 46 ms |

**Endpoints and providers** (RFC 0007 §18.6). Everything above runs in
the process. Three things can send text out of it, and all three need the
same permission.

| What | Variables | What leaves the process | Queries |
|---|---|---|---|
| Accelerator endpoint | `RUECA_EMBED_ENDPOINT`, `_MODEL`, `_KEY` | the text of the symbols being embedded, while indexing | embedded locally |
| Reranker endpoint | `RUECA_RERANK_ENDPOINT`, `_MODEL`, `_KEY` | each query and the text of its first K candidates | sent with the candidates |
| Provider preset | `--embed=remote:<provider>/<model>`, `RUECA_RERANK_PRESET=remote:…`, the provider's API key | the text of every embedded symbol, then every query; or each query with its candidates | **sent to the provider** |

*`allow_remote`.* `[retrieval] allow_remote = true` in `<store>/rueca.toml`
is the one switch for all three (`rueca_embed::remote_gate`). It is
`false` unless the file says otherwise, and **no environment variable
sets it**: a URL or an API key in the environment never sends code out by
itself.

- `rueca index` refuses an endpoint or a `remote:` preset before it reads
  a file: `RUECA_EMBED_ENDPOINT would send the text of every embedded
  symbol to http://gpu-box:8080, and allow_remote is false: nothing was
  sent. To allow it, set [retrieval] allow_remote = true in
  <store>/rueca.toml; to keep everything on this machine, unset
  RUECA_EMBED_ENDPOINT`.
- `rueca-org.toml` takes the same key, and for `rueca index --org` it
  decides whatever the store's file says: an organization file with
  `allow_remote = false` forbids it, one with `true` allows it, one
  without the key defers to the store.
- A process that answers queries reads the store's key. A reranker
  endpoint or a provider that is not allowed leaves the first-stage (or
  lexical) answer, and `retrieval.warnings` carries the same message.
- An answer that used one says so: `retrieval.remote` holds `"query"`
  and / or `"rerank"` (`docs/tools.md`).
- Bearer tokens and API keys are never printed: errors and records show
  scheme, host and port of an endpoint only.

*Accelerator endpoint.* An OpenAI-compatible server (`POST
/v1/embeddings`: llama-server, vLLM, TEI) that holds the weights of a
catalogue model the machine also has as a file, typically on a GPU box.

```sh
# <store>/rueca.toml: [retrieval] allow_remote = true
RUECA_EMBED_ENDPOINT=http://gpu-box:8080 RUECA_EMBED_ENDPOINT_MODEL=qwen3-embedding-0.6b \
  rueca index --embed
```

- **The probe.** Before anything is embedded, eight fixed texts (code in
  five languages, prose, a two-character input, and one longer than any
  token budget) are embedded both ways, and the endpoint is refused
  unless the mean cosine of the pairs is at least **0.99**
  (`rueca_embed::endpoint`). A server with other weights, another pooling
  or a missing end-of-text token fails it; a server that answers another
  width fails before that. With real weights (`minilm-l6-22m`), a server
  holding the same file passes, and one holding `granite-small-47m`, a
  different model of the same 384 dimensions, is refused at a mean cosine
  of 0.007 (`the_probe_tells_the_presets_weights_from_another_models`).
- **The local file is still needed**: it embeds the probe's texts,
  decides what a token budget keeps, and is what queries use. Only the
  prefix of a document that the local tokenizer keeps within the budget
  is sent (`Embedder::kept_text`), so the server never embeds more than
  the local runtime would.
- **The vectors are the preset's.** They take its embed key and mix in
  the cache with the ones the local runtime computes; the audit record
  and the progress record say `backend: "endpoint"`. A failed probe
  leaves the snapshot lexical and `rueca status` shows the reason.
- Requests hold up to 64 documents (16,384 tokens as the local tokenizer
  counts), are retried on 429, 5xx and transport errors (5 attempts,
  exponential backoff or the answer's `Retry-After`), and a 4xx fails at
  once with the server's message.
- **Checked against llama-server** (llama.cpp b13893, `--embedding
  --pooling last`, the `qwen3-0.6b-q8` file, Metal): the probe's mean
  cosine rounds to 1.0000, the 1,277 symbols of a repository embed in
  36 s, and 12 semantic questions rank the same symbols in the same order
  as with locally embedded vectors (scores within 0.002). vLLM and TEI
  were not run *(unverified)*.

*Reranker endpoint.* A Cohere-shaped rerank API: `POST <url>/v1/rerank`
with `{"model", "query", "documents", "top_n"}`, answered by `results`
(or `data`) rows of `index` and `relevance_score`, or a bare array of
`index` and `score`. `RUECA_RERANK_ENDPOINT` replaces the local weights
(setting it with `RUECA_RERANK_PRESET` is an error), has no probe (there
is nothing local to compare with), and its reranker is named
`endpoint:<model>` in answers. A base URL that already ends in `/v1` or
`/rerank` is used as given.

- **Checked against llama-server** (llama.cpp b13893, `--reranking` with
  the Qwen3-Reranker file): the request is accepted and the answer read,
  and answers carry `"remote": ["rerank"]`.
- **The order is the server's.** An endpoint applies its own prompt and
  its own cut, not the local preset's instruction and 256 tokens: on 8
  questions that server shared 65% of the local preset's first five.
- TEI was not run. Its documented `/rerank` route takes `texts`, not
  `documents`, so it is not expected to accept this request
  *(unverified)*; vLLM documents the Cohere shape *(unverified)*.

*Provider presets.* `remote:<provider>/<model>` names a model behind a
provider's API: `voyage` (embeddings and rerank, `VOYAGE_API_KEY`),
`openai` (embeddings, `OPENAI_API_KEY`), `gemini` (embeddings,
`GEMINI_API_KEY`), `cohere` (rerank, `COHERE_API_KEY`). `rueca models
list` shows the ones RFC 0007 §3.5 compared; any other model of those
providers works by name. Amazon Bedrock is not implemented (SigV4).

- **The exception.** A provider has no local weights, so the query is
  embedded by the provider too. It is the one case where a query leaves
  the machine to be embedded; `rueca index` warns when it starts, and
  every such answer carries `"remote": ["query"]`.
- The embed key hashes provider, model, API version, width, text builder
  version and token budget (`EmbedKey::remote`), in a domain of its own:
  it never equals a local model's. A provider that changes weights behind
  a name is not detected, and there is nothing to probe against.
- `RUECA_VOYAGE_BASE_URL`, `RUECA_OPENAI_BASE_URL`, `RUECA_GEMINI_BASE_URL`
  and `RUECA_COHERE_BASE_URL` point a provider's client at a proxy or a
  gateway.
- **Never exercised against a real provider.** The project's tests and
  bench send nothing to one: each client is checked against a local fake
  of the API (request shape, authentication header, batching, retries,
  normalization). Their quality is not measured; their tier is
  `unmeasured`.

**Enabling it.** Semantic search is **off unless an argument or the
environment enables it**:

| Source | Enables | Disables | Picks the preset |
|---|---|---|---|
| argument | `--embed`, `--embed=PRESET` | `--no-embed` | `--embed=PRESET` |
| environment | `RUECA_EMBED=1` (`true`, `on`, `yes`), `RUECA_EMBED=<preset>` | `RUECA_EMBED` unset, empty, `0`, `false`, `off`, `no` | `RUECA_EMBED=<preset>`, then `RUECA_EMBED_MODEL` (a custom model) or `RUECA_EMBED_PRESET` |
| `[retrieval]` in `<store>/rueca.toml` | never | — | `preset` (unless `"off"`) |

Precedence is argument > environment > file > built-in default
(`qwen3-0.6b-q8`): `--no-embed` beats `RUECA_EMBED=1`, `--embed` beats
`RUECA_EMBED=0`, and the file only chooses the preset and parameters once
something else has enabled embedding. Queries need no switch: a snapshot
indexed with vectors is searched in `hybrid` mode when its model loads.

```toml
[retrieval]
preset = "qwen3-0.6b-q8"   # the preset once enabled ("off": the default preset)
dims = 1024                # width stored in segments
alpha = 0.5                # BM25 weight of the hybrid fusion
fusion_n = 100             # candidates per list
normalization = "minmax"   # or "theoretical"
rerank = false             # the reranker stage (*Rerankers*)
rerank_k = 50              # candidates it scores
rerank_preset = "qwen3-reranker-0.6b-q8"
allow_remote = false       # endpoints and `remote:` presets (*Endpoints and providers*)
```

`RUECA_FUSION_ALPHA`, `RUECA_FUSION_N` and `RUECA_FUSION_NORM` override the
fusion keys (experiment knobs for the bench's sweep). `RUECA_VECTOR_MASK`
is a measurement knob too: a share in `[0, 1)` answers as if only that
share of each snapshot's vectors existed, hiding the others by vector key
and scoring them by the lexical-only rule. A cold embed runs in key order,
so a mask of 0.5 is what a snapshot published at 50% coverage answers; the
bench measures partial coverage with it (`RUECA_BENCH_VECTOR_MASK`).

**Tests** never download weights: `rueca_index::index_worktree_with_embedder`
/ `refs::index_ref_with_embedder` and `rueca_query::Engine::with_query_embedder`
take the embedder from the caller, and the tests pass the deterministic
`rueca_embed::hashing::HashingEmbedder`; the production entry points
(`index_worktree`, `Engine::new`) always use the presets. Tests against
real weights run only with `RUECA_EMBED_TESTS=1`. Endpoints and providers
are tested against a one-thread HTTP server on a loopback port
(`crates/rueca-embed/tests/common`): no test calls a real one.

**Fallback runtime.** RFC 0007 §4.2 names `fastembed` (candle) as the
fallback should the llama.cpp build break cargo-dist or the size budget.
Phase 0 measured `fastembed` 7.7.1 with only `qwen3-text` on the same
`Q8_0` file: it builds in pure Rust (plus Oniguruma for the tokenizer) and
its vectors match the reference (cosine ≥ 0.999), but it needs the
model's `tokenizer.json` beside the GGUF file, runs on the CPU at about
0.7× llama.cpp's speed with about twice the memory, and its Metal path
fails on Qwen3 (`no metal implementation for qk-norm-rope`). It is not in
the tree; llama.cpp builds, links statically and adds about 11 MB to the
release binary.
