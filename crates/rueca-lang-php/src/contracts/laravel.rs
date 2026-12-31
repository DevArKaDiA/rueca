//! Laravel route registrations: the routes of a file, the handler each
//! one names, and the route files a file mounts.
//!
//! - **Routes**: `Route::get('/x', …)` (`post`, `put`, `patch`, `delete`,
//!   `options`, `any` = `*`, `match([…], …)`), also at the end of a chain
//!   (`Route::middleware('a')->get(…)`); `Route::resource` /
//!   `apiResource` expanded to their actions (nested `photos.comments`
//!   too), honoring a literal `only` / `except` (chained or in the options
//!   array).
//! - **Groups** ([`Scope`]): the `prefix`, `namespace` and `controller` of
//!   the registration's own chain and of every `group(…)` whose closure
//!   holds it (chained `Route::prefix('v1')->group(…)` or the attribute
//!   array `Route::group(['prefix' => 'v1'], …)`), outer first, merged as
//!   Laravel does (a namespace starting with `\` replaces the outer one).
//!   A prefix that is not a literal is left out; a namespace that is not
//!   one makes relative handlers unknown.
//! - **Handlers** ([`handler`]): `'Controller@method'` (relative to the
//!   group namespace unless it starts with `\`), `[Controller::class,
//!   'method']` (through the file's `use`s), `['uses' => 'Controller@m']`,
//!   an invokable `Controller::class` / `'Controller'` (`__invoke`), a bare
//!   method name inside `Route::controller(X::class)->group(…)`, and the
//!   actions of a resource controller. Closures and anything dynamic name
//!   no handler.
//! - **Mounts** ([`rueca_model::RouteMount`]): a group given a file
//!   (`…->group(base_path('routes/api.php'))`), a `require` / `include` of a
//!   static path inside a group closure (or at the top level of a route
//!   file), `$this->loadRoutesFrom(…)`, and `->withRouting(web: …, api: …,
//!   apiPrefix: …)` of `bootstrap/app.php`. `$this->namespace` is read from
//!   the `$namespace` property of the class.

use rueca_extract::tree_sitter::Node;
use rueca_model::contract::{HandlerRef, RouteMount};

use super::clients::verb;
use super::render::{array_value, plain_string, string_list};
use super::routes::{ROUTER_VARIABLES, compose, provide};
use super::{Ctx, arguments, call_name, positional};

/// A class a route names: `relative` to the namespace of the file's mount
/// (a string action) or fully qualified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClassName {
    name: String,
    relative: bool,
}

/// What the groups around a registration (and its own chain) say.
#[derive(Debug, Default)]
pub(super) struct Scope {
    /// Path prefixes, outer first.
    pub(super) prefixes: Vec<String>,
    /// Group namespace (empty = none); `None` when a part is not literal.
    namespace: Option<String>,
    /// The `controller(X::class)` of the innermost group that has one.
    controller: Option<ClassName>,
    /// Group closures around the registration.
    groups: usize,
}

/// One group attribute.
enum Attr {
    Prefix(String),
    Namespace(Option<String>),
    Controller(Option<ClassName>),
}

impl Scope {
    fn apply(&mut self, attr: Attr) {
        match attr {
            Attr::Prefix(p) => self.prefixes.push(p),
            Attr::Controller(c) => self.controller = c,
            Attr::Namespace(new) => {
                self.namespace = match (self.namespace.take(), new) {
                    (_, None) => None,
                    (_, Some(n)) if n.starts_with('\\') => Some(n.trim_matches('\\').to_string()),
                    (None, Some(_)) => None,
                    (Some(old), Some(n)) => Some(join_namespace(&old, &n)),
                }
            }
        }
    }

    /// The class a string action names: fully qualified when it starts
    /// with `\`, else under the group namespace and relative to the mount.
    fn class_ref(&self, class: &str) -> Option<ClassName> {
        let bare = class.trim_start_matches('\\');
        if bare.is_empty() || !bare.split('\\').all(is_ident) {
            return None;
        }
        if class.starts_with('\\') {
            return Some(ClassName { name: bare.to_string(), relative: false });
        }
        let ns = self.namespace.as_deref()?;
        Some(ClassName { name: join_namespace(ns, bare), relative: true })
    }

    fn prefix(&self) -> String {
        compose(&self.prefixes, "").trim_matches('/').to_string()
    }
}

fn join_namespace(a: &str, b: &str) -> String {
    let (a, b) = (a.trim_matches('\\'), b.trim_matches('\\'));
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}\\{b}"),
    }
}

/// An identifier: a class name segment or a method name.
fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}

/// A PHP string value with its `\\` escapes read (`'App\\Http'`).
fn unescape(s: &str) -> String {
    s.replace("\\\\", "\\")
}

fn href(class: ClassName, method: &str) -> HandlerRef {
    HandlerRef { name: format!("{}::{method}", class.name), relative: class.relative }
}

// -------------------------------------------------------------------------
// Routes
// -------------------------------------------------------------------------

/// Whether a scoped call's class is Laravel's `Route` facade (imported, or
/// the global alias).
fn is_route_facade(cx: &Ctx<'_, '_>, call: Node<'_>) -> bool {
    call.kind() == "scoped_call_expression"
        && call.child_by_field_name("scope").is_some_and(|s| {
            let fqn = cx.class_fqn(&cx.text(s));
            fqn == "Route" || fqn == "Illuminate\\Support\\Facades\\Route"
        })
}

/// The `Route::…` call at the root of a member-call chain, if any.
pub(super) fn route_root<'t>(cx: &Ctx<'_, '_>, call: Node<'t>) -> Option<Node<'t>> {
    let mut cur = call;
    loop {
        match cur.kind() {
            "scoped_call_expression" => return is_route_facade(cx, cur).then_some(cur),
            "member_call_expression" | "nullsafe_member_call_expression" => cur = cur.child_by_field_name("object")?,
            _ => return None,
        }
    }
}

/// A call in a chain rooted at `Route::`: a route, a resource, or a group
/// that mounts a file.
pub(super) fn route<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>) {
    let Some(name) = call_name(call, cx.src) else { return };
    let args = positional(call, cx.src);
    let (methods, path, action) = match name.as_str() {
        "any" => (vec!["*".to_string()], args.first(), args.get(1)),
        "match" => (args.first().map(|a| string_list(*a, cx.src)).unwrap_or_default(), args.get(1), args.get(2)),
        "resource" | "apiResource" => return resource(cx, call, &name, &args),
        "group" => return mount_group(cx, call, &args),
        n => match verb(n) {
            Some(m) => (vec![m.to_string()], args.first(), args.get(1)),
            None => return,
        },
    };
    let Some(path) = path.and_then(|p| plain_string(*p, cx.src)) else { return };
    let scope = scope_of(cx, call);
    let handler = action.and_then(|a| handler(cx, *a, &scope));
    let owner = cx.enclosing(call);
    let start = cx.hints.len();
    provide(cx, call, &methods, &compose(&scope.prefixes, &path), owner, "laravel");
    cx.hints[start..].iter_mut().for_each(|h| h.handler = handler.clone());
}

/// Resource actions: name, method, path after the resource. `create` and
/// `edit` (last) are not part of an `apiResource`.
const RESOURCE_ACTIONS: &[(&str, &str, &str)] = &[
    ("index", "GET", ""),
    ("store", "POST", ""),
    ("show", "GET", "{}"),
    ("update", "PUT", "{}"),
    ("update", "PATCH", "{}"),
    ("destroy", "DELETE", "{}"),
    ("create", "GET", "create"),
    ("edit", "GET", "{}/edit"),
];

/// `Route::resource('photos', PhotoController::class)`: the seven (five
/// for `apiResource`) resource routes, each on its controller action.
fn resource<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>, name: &str, args: &[Node<'t>]) {
    let Some(base) = args.first().and_then(|f| plain_string(*f, cx.src)) else { return };
    let options = ResourceOptions::of(cx, call, args.get(2).copied());
    let nested = base.contains('.');
    if base.is_empty() || (nested && options.shallow) {
        return;
    }
    let base = base.split('.').collect::<Vec<_>>().join("/{}/");
    let scope = scope_of(cx, call);
    let class = args.get(1).and_then(|c| match c.kind() {
        "class_constant_access_expression" => class_constant(cx, *c),
        _ => plain_string(*c, cx.src).and_then(|s| scope.class_ref(&unescape(&s))),
    });
    let count = if name == "resource" { RESOURCE_ACTIONS.len() } else { RESOURCE_ACTIONS.len() - 2 };
    let owner = cx.enclosing(call);
    for (action, method, tail) in &RESOURCE_ACTIONS[..count] {
        if !options.allows(action) {
            continue;
        }
        let full = compose(&scope.prefixes, &format!("{base}/{tail}"));
        let start = cx.hints.len();
        provide(cx, call, &[method.to_string()], &full, owner, "laravel");
        let handler = class.clone().map(|c| href(c, action));
        cx.hints[start..].iter_mut().for_each(|h| h.handler = handler.clone());
    }
}

/// The `only` / `except` / `shallow` of a resource registration: calls
/// chained after it and keys of its options array. A list that is not
/// literal filters nothing.
#[derive(Default)]
struct ResourceOptions {
    only: Option<Vec<String>>,
    except: Vec<String>,
    shallow: bool,
}

impl ResourceOptions {
    fn of<'t>(cx: &Ctx<'t, '_>, call: Node<'t>, array: Option<Node<'t>>) -> Self {
        let mut out = ResourceOptions::default();
        let list = |n: Node<'t>| Some(string_list(n, cx.src)).filter(|l| !l.is_empty());
        if let Some(a) = array {
            out.only = array_value(a, "only", cx.src).and_then(list);
            out.except = array_value(a, "except", cx.src).and_then(list).unwrap_or_default();
            out.shallow = array_value(a, "shallow", cx.src).is_some();
        }
        // `->only(['index', 'show'])`, `->only('index', 'show')`.
        let listed = |call: Node<'t>| {
            let lists: Vec<Vec<String>> =
                positional(call, cx.src).into_iter().map(|a| string_list(a, cx.src)).collect();
            (!lists.is_empty() && lists.iter().all(|l| !l.is_empty())).then(|| lists.concat())
        };
        let mut cur = call;
        while let Some(outer) = cur.parent().filter(|p| p.child_by_field_name("object") == Some(cur)) {
            match call_name(outer, cx.src).as_deref() {
                Some("only") => out.only = listed(outer).or(out.only.take()),
                Some("except") => out.except.extend(listed(outer).unwrap_or_default()),
                Some("shallow") => out.shallow = true,
                _ => {}
            }
            cur = outer;
        }
        out
    }

    fn allows(&self, action: &str) -> bool {
        self.only.as_ref().is_none_or(|o| o.iter().any(|a| a == action)) && !self.except.iter().any(|a| a == action)
    }
}

// -------------------------------------------------------------------------
// Groups
// -------------------------------------------------------------------------

/// The scope of `node`: the attributes of the groups whose closures hold
/// it, outer first, then those of its own chain.
pub(super) fn scope_of<'t>(cx: &Ctx<'t, '_>, node: Node<'t>) -> Scope {
    let mut layers = vec![chain_attrs(cx, node)];
    let mut groups = 0;
    let mut cur = node.parent();
    while let Some(n) = cur {
        if let Some(group) = group_of_closure(cx, n) {
            let mut attrs = chain_attrs(cx, group);
            attrs.extend(array_attrs(cx, group));
            layers.push(attrs);
            groups += 1;
        }
        cur = n.parent();
    }
    let mut scope = Scope { namespace: Some(String::new()), groups, ..Scope::default() };
    layers.into_iter().rev().flatten().for_each(|a| scope.apply(a));
    scope
}

/// Whether `call` is a route group: `…->group(…)` in a chain rooted at
/// `Route::`, or `$router->group([…], …)` (Lumen, an injected router).
fn is_group<'t>(cx: &Ctx<'t, '_>, call: Node<'t>) -> bool {
    call_name(call, cx.src).as_deref() == Some("group")
        && (route_root(cx, call).is_some()
            || (is_router(cx, call.child_by_field_name("object"))
                && positional(call, cx.src).first().is_some_and(|a| a.kind() == "array_creation_expression")))
}

/// `$router`, `$app`, `…->router`.
fn is_router(cx: &Ctx<'_, '_>, object: Option<Node<'_>>) -> bool {
    object.is_some_and(|o| match o.kind() {
        "variable_name" => ROUTER_VARIABLES.contains(&cx.text(o).as_str()),
        "member_access_expression" => o.child_by_field_name("name").is_some_and(|n| cx.text(n) == "router"),
        _ => false,
    })
}

/// The group call `n` (a closure) is an argument of.
fn group_of_closure<'t>(cx: &Ctx<'t, '_>, n: Node<'t>) -> Option<Node<'t>> {
    if !matches!(n.kind(), "anonymous_function" | "arrow_function") {
        return None;
    }
    let call = n.parent()?.parent()?.parent()?;
    is_group(cx, call).then_some(call)
}

/// `prefix(…)`, `namespace(…)` and `controller(…)` calls along the chain
/// `node` ends, root first.
fn chain_attrs<'t>(cx: &Ctx<'t, '_>, node: Node<'t>) -> Vec<Attr> {
    let mut out = Vec::new();
    let mut cur = node.child_by_field_name("object");
    while let Some(n) = cur {
        let args = positional(n, cx.src);
        if let (Some(name), [value]) = (call_name(n, cx.src), args.as_slice()) {
            out.extend(attr(cx, &name, *value));
        }
        cur = n.child_by_field_name("object");
    }
    out.reverse();
    out
}

/// `['prefix' => 'api', 'namespace' => 'Api']` as the first argument of a
/// group.
fn array_attrs<'t>(cx: &Ctx<'t, '_>, group: Node<'t>) -> Vec<Attr> {
    let Some(first) = positional(group, cx.src).first().copied() else { return Vec::new() };
    ["prefix", "namespace", "controller"]
        .iter()
        .filter_map(|key| attr(cx, key, array_value(first, key, cx.src)?))
        .collect()
}

fn attr<'t>(cx: &Ctx<'t, '_>, name: &str, value: Node<'t>) -> Option<Attr> {
    match name {
        "prefix" => plain_string(value, cx.src).map(Attr::Prefix),
        "namespace" => Some(Attr::Namespace(namespace_value(cx, value, 0))),
        "controller" => Some(Attr::Controller(match value.kind() {
            "class_constant_access_expression" => class_constant(cx, value),
            _ => plain_string(value, cx.src).and_then(|s| {
                let s = unescape(&s);
                let name = s.trim_start_matches('\\');
                name.split('\\').all(is_ident).then(|| ClassName { name: name.to_string(), relative: false })
            }),
        })),
        _ => None,
    }
}

/// A namespace attribute: a string, `null`, `$this->namespace` (the
/// property's literal default in the class; none when the class declares
/// no such property, as in the framework's provider), and `.`
/// concatenations of them.
fn namespace_value<'t>(cx: &Ctx<'t, '_>, node: Node<'t>, depth: usize) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match node.kind() {
        "string" | "encapsed_string" => plain_string(node, cx.src).map(|s| unescape(&s)),
        "null" => Some(String::new()),
        "parenthesized_expression" => namespace_value(cx, node.named_child(0)?, depth + 1),
        "binary_expression" => {
            let op = node.child_by_field_name("operator")?;
            if cx.text(op) != "." {
                return None;
            }
            let l = namespace_value(cx, node.child_by_field_name("left")?, depth + 1)?;
            let r = namespace_value(cx, node.child_by_field_name("right")?, depth + 1)?;
            Some(format!("{l}{r}"))
        }
        "member_access_expression" => {
            let object = node.child_by_field_name("object")?;
            let name = node.child_by_field_name("name")?;
            if cx.text(object) != "$this" || cx.text(name) != "namespace" {
                return None;
            }
            namespace_property(cx, node)
        }
        _ => None,
    }
}

/// The default of the `$namespace` property of the class around `node`.
fn namespace_property<'t>(cx: &Ctx<'t, '_>, node: Node<'t>) -> Option<String> {
    let mut cur = node.parent();
    let class = loop {
        let n = cur?;
        if n.kind() == "class_declaration" {
            break n;
        }
        cur = n.parent();
    };
    let body = class.child_by_field_name("body")?;
    let mut c = body.walk();
    for decl in body.named_children(&mut c).filter(|d| d.kind() == "property_declaration") {
        let mut pc = decl.walk();
        for element in decl.named_children(&mut pc).filter(|e| e.kind() == "property_element") {
            if element.child_by_field_name("name").is_none_or(|n| cx.text(n) != "$namespace") {
                continue;
            }
            return match element.child_by_field_name("default_value") {
                Some(v) => namespace_value(cx, v, 1),
                None => Some(String::new()),
            };
        }
    }
    Some(String::new())
}

// -------------------------------------------------------------------------
// Handlers
// -------------------------------------------------------------------------

/// `X::class` as a fully qualified class (not `self` / `static`).
fn class_constant(cx: &Ctx<'_, '_>, node: Node<'_>) -> Option<ClassName> {
    let (class, constant) = (node.named_child(0)?, node.named_child(1)?);
    let text = cx.text(class);
    if cx.text(constant) != "class" || !matches!(class.kind(), "name" | "qualified_name") {
        return None;
    }
    if matches!(text.as_str(), "self" | "static" | "parent") {
        return None;
    }
    Some(ClassName { name: cx.declared_fqn(&text), relative: false })
}

/// The handler a route action names (see the module docs); `None` for a
/// closure or anything not literal.
pub(super) fn handler<'t>(cx: &Ctx<'t, '_>, action: Node<'t>, scope: &Scope) -> Option<HandlerRef> {
    match action.kind() {
        "string" | "encapsed_string" => string_action(&unescape(&plain_string(action, cx.src)?), scope),
        "class_constant_access_expression" => class_constant(cx, action).map(|c| href(c, "__invoke")),
        "array_creation_expression" => {
            if let Some(uses) = array_value(action, "uses", cx.src) {
                return (uses.kind() != "array_creation_expression").then(|| handler(cx, uses, scope)).flatten();
            }
            let mut c = action.walk();
            let items: Vec<Node<'t>> = action.named_children(&mut c).collect();
            let [class, method] = items.as_slice() else { return None };
            if class.named_child_count() != 1 || method.named_child_count() != 1 {
                return None;
            }
            let (class, method) = (class.named_child(0)?, method.named_child(0)?);
            let method = plain_string(method, cx.src).filter(|m| is_ident(m))?;
            let class = match class.kind() {
                "class_constant_access_expression" => class_constant(cx, class)?,
                _ => {
                    let s = unescape(&plain_string(class, cx.src)?);
                    let name = s.trim_start_matches('\\');
                    name.split('\\').all(is_ident).then(|| ClassName { name: name.to_string(), relative: false })?
                }
            };
            Some(href(class, &method))
        }
        _ => None,
    }
}

/// `'Controller@method'`, a method of the group's controller, or an
/// invokable `'Controller'`.
fn string_action(action: &str, scope: &Scope) -> Option<HandlerRef> {
    if let Some((class, method)) = action.split_once('@') {
        return is_ident(method).then(|| scope.class_ref(class)).flatten().map(|c| href(c, method));
    }
    if let Some(controller) = scope.controller.as_ref().filter(|_| is_ident(action)) {
        return Some(href(controller.clone(), action));
    }
    let class_like = action.rsplit('\\').next().is_some_and(|last| last.starts_with(|c: char| c.is_ascii_uppercase()));
    class_like.then(|| scope.class_ref(action)).flatten().map(|c| href(c, "__invoke"))
}

// -------------------------------------------------------------------------
// Mounts
// -------------------------------------------------------------------------

/// A route file as written: `base_path('routes/api.php')` /
/// `app_path('…')` (relative to the application root), or a static path
/// (`__DIR__ . '/../routes/api.php'`).
fn mount_path(cx: &Ctx<'_, '_>, node: Node<'_>) -> Option<(String, bool)> {
    if node.kind() == "function_call_expression" {
        let function = cx.text(node.child_by_field_name("function")?);
        let dir = match function.trim_start_matches('\\') {
            "base_path" => "",
            "app_path" => "app/",
            _ => return crate::extract::static_path(node, cx.src, 0).map(|p| (p, false)),
        };
        let args = positional(node, cx.src);
        let [path] = args.as_slice() else { return None };
        let path = plain_string(*path, cx.src)?;
        let path = path.trim_start_matches('/');
        return (!path.is_empty()).then(|| (format!("{dir}{path}"), true));
    }
    crate::extract::static_path(node, cx.src, 0).filter(|p| !p.is_empty()).map(|p| (p, false))
}

fn push_mount(cx: &mut Ctx<'_, '_>, site: Node<'_>, path: (String, bool), prefix: String, namespace: Option<String>) {
    let (target, from_root) = path;
    cx.mounts.push(RouteMount { target, from_root, prefix, namespace, span: rueca_extract::span_of(site) });
}

/// `…->group(<file>)`: the file is mounted under the group's attributes.
fn mount_group<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>, args: &[Node<'t>]) {
    let Some(path) = args.last().and_then(|a| mount_path(cx, *a)) else { return };
    let mut scope = scope_of(cx, call);
    array_attrs(cx, call).into_iter().for_each(|a| scope.apply(a));
    push_mount(cx, call, path, scope.prefix(), scope.namespace);
}

/// Mounts that are not rooted at `Route::`: `$router->group([…], <file>)`,
/// `$this->loadRoutesFrom(<file>)`, `->withRouting(web: …, api: …)`.
/// Whether `call` was one.
pub(super) fn mount_call<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>) -> bool {
    let before = cx.mounts.len();
    match call_name(call, cx.src).as_deref() {
        Some("group") if is_group(cx, call) => mount_group(cx, call, &positional(call, cx.src)),
        Some("loadRoutesFrom") => {
            let args = positional(call, cx.src);
            if let Some(path) = args.first().and_then(|a| mount_path(cx, *a)) {
                let scope = scope_of(cx, call);
                push_mount(cx, call, path, scope.prefix(), scope.namespace);
            }
        }
        Some("withRouting") => with_routing(cx, call),
        _ => {}
    }
    cx.mounts.len() > before
}

/// Laravel 11 `->withRouting(web: __DIR__.'/../routes/web.php', api: …,
/// apiPrefix: 'api/v1')`: `api` files are under `apiPrefix` (`api` when
/// absent).
fn with_routing<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>) {
    let args = arguments(call, cx.src);
    let value = |name: &str| args.iter().find(|(n, _)| n.as_deref() == Some(name)).map(|(_, v)| *v);
    let api_prefix = match value("apiPrefix") {
        Some(v) => plain_string(v, cx.src).unwrap_or_default(),
        None => "api".to_string(),
    };
    for (name, prefix) in [("web", String::new()), ("api", api_prefix)] {
        let Some(v) = value(name) else { continue };
        let mut c = v.walk();
        let files: Vec<Node<'t>> = match v.kind() {
            "array_creation_expression" => v.named_children(&mut c).filter_map(|e| e.named_child(0)).collect(),
            _ => vec![v],
        };
        for file in files {
            if let Some(path) = mount_path(cx, file) {
                let prefix = prefix.trim_matches('/').to_string();
                push_mount(cx, call, path, prefix, Some(String::new()));
            }
        }
    }
}

/// `require` / `include` of a static path: a mount when inside a group
/// closure; at the top level, a mount if the file turns out to declare
/// Laravel routes ([`Ctx::finish_mounts`]).
pub(super) fn include<'t>(cx: &mut Ctx<'t, '_>, node: Node<'t>) {
    let Some(path) = node.named_child(0).and_then(|a| mount_path(cx, a)) else { return };
    let scope = scope_of(cx, node);
    if scope.groups > 0 {
        push_mount(cx, node, path, scope.prefix(), scope.namespace);
    } else if cx.enclosing(node).is_none() {
        let (target, from_root) = path;
        let span = rueca_extract::span_of(node);
        cx.top_includes.push(RouteMount {
            target,
            from_root,
            prefix: String::new(),
            namespace: Some(String::new()),
            span,
        });
    }
}
