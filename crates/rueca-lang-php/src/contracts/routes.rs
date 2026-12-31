//! HTTP providers: Symfony route attributes, Slim / Lumen `$app->get(…)`,
//! and what they share with Laravel's route registrations (`laravel.rs`).

use rueca_extract::tree_sitter::Node;
use rueca_model::contract::http_key;
use rueca_model::{ContractKind, ContractSide, LocalDefId};

use super::clients::verb;
use super::laravel;
use super::render::{plain_string, string_list};
use super::{Ctx, call_name, named, positional};

/// Variables taken as a Slim / Lumen application or router.
pub(super) const ROUTER_VARIABLES: &[&str] = &["$app", "$router", "$group", "$r"];

/// Composes a route path from its prefixes (outer first): one leading
/// `/`, no doubled separators.
pub(super) fn compose(prefixes: &[String], path: &str) -> String {
    let parts: Vec<&str> = prefixes
        .iter()
        .map(String::as_str)
        .chain([path])
        .map(|p| p.trim_matches('/'))
        .filter(|p| !p.is_empty())
        .collect();
    format!("/{}", parts.join("/"))
}

/// One provider hint per method with evidence `node`.
pub(super) fn provide(
    cx: &mut Ctx<'_, '_>,
    node: Node<'_>,
    methods: &[String],
    path: &str,
    owner: Option<LocalDefId>,
    fw: &str,
) {
    for m in methods {
        if let Some(key) = http_key(Some(m.as_str()).filter(|m| *m != "*"), path) {
            cx.push(ContractSide::Provides, ContractKind::Http, key, node, owner, fw);
        }
    }
}

/// Route registrations (Laravel, Slim / Lumen). Whether `call` was a call
/// on a router (a route or not), so it is no HTTP client call.
pub(super) fn route_call<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>) -> bool {
    if laravel::route_root(cx, call).is_some() {
        laravel::route(cx, call);
        return true;
    }
    if laravel::mount_call(cx, call) {
        return true;
    }
    slim(cx, call)
}

// -------------------------------------------------------------------------
// Slim / Lumen
// -------------------------------------------------------------------------

/// `$app->get('/x', handler)` / `$router->post(…)` with a handler argument
/// (a closure, `'Ctl@m'`, `[Ctl::class, 'm']`, `Ctl::class`). Whether it
/// was one.
fn slim<'t>(cx: &mut Ctx<'t, '_>, call: Node<'t>) -> bool {
    if call.kind() != "member_call_expression" {
        return false;
    }
    let object = call.child_by_field_name("object").filter(|o| o.kind() == "variable_name");
    if !object.is_some_and(|o| ROUTER_VARIABLES.contains(&cx.text(o).as_str())) {
        return false;
    }
    let Some(name) = call_name(call, cx.src) else { return false };
    let method = match name.as_str() {
        "any" => "*",
        n => match verb(n) {
            Some(m) => m,
            None => return false,
        },
    };
    let args = positional(call, cx.src);
    let path = args.first().and_then(|a| plain_string(*a, cx.src)).filter(|p| p.starts_with('/'));
    let (Some(path), Some(handler)) = (path, args.get(1)) else { return false };
    if !is_handler(cx, *handler) {
        return false;
    }
    let owner = cx.enclosing(call);
    let scope = laravel::scope_of(cx, call);
    let start = cx.hints.len();
    provide(cx, call, &[method.to_string()], &compose(&scope.prefixes, &path), owner, "php-router");
    let handler = laravel::handler(cx, *handler, &scope);
    cx.hints[start..].iter_mut().for_each(|h| h.handler = handler.clone());
    true
}

fn is_handler(cx: &Ctx<'_, '_>, n: Node<'_>) -> bool {
    match n.kind() {
        "anonymous_function" | "arrow_function" | "class_constant_access_expression" => true,
        "string" | "encapsed_string" => plain_string(n, cx.src).is_some_and(|s| s.contains('@') || s.contains(':')),
        "array_creation_expression" => n
            .named_child(0)
            .and_then(|e| e.named_child(0))
            .is_some_and(|e| e.kind() == "class_constant_access_expression"),
        _ => false,
    }
}

// -------------------------------------------------------------------------
// Symfony
// -------------------------------------------------------------------------

/// The Symfony `Route` attributes of a declaration.
fn route_attributes<'t>(cx: &Ctx<'_, '_>, decl: Node<'t>) -> Vec<Node<'t>> {
    let Some(list) = decl.child_by_field_name("attributes") else { return Vec::new() };
    let mut out = Vec::new();
    let mut stack = vec![list];
    while let Some(n) = stack.pop() {
        if n.kind() == "attribute" {
            let name = n.named_child(0).map(|c| cx.class_fqn(&cx.text(c))).unwrap_or_default();
            if name.starts_with("Symfony\\Component\\Routing\\") && name.ends_with("\\Route") {
                out.push(n);
            }
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.named_children(&mut c));
    }
    out.reverse();
    out
}

/// The path of a `#[Route]` attribute (first argument or `path:`).
fn attribute_path(cx: &Ctx<'_, '_>, attr: Node<'_>) -> Option<String> {
    positional(attr, cx.src)
        .first()
        .copied()
        .or_else(|| named(attr, "path", cx.src))
        .and_then(|p| plain_string(p, cx.src))
}

/// `#[Route('/prefix')] class C { #[Route('/x', methods: ['GET'])] function m() }`.
pub(super) fn symfony_class(cx: &mut Ctx<'_, '_>, class: Node<'_>) {
    if !cx.uses.values().any(|u| u.starts_with("Symfony\\Component\\Routing\\")) {
        return;
    }
    let prefix: Vec<String> =
        route_attributes(cx, class).first().and_then(|a| attribute_path(cx, *a)).into_iter().collect();
    let Some(body) = class.child_by_field_name("body") else { return };
    let mut c = body.walk();
    let methods: Vec<Node<'_>> = body.named_children(&mut c).filter(|m| m.kind() == "method_declaration").collect();
    for m in methods {
        let owner = m.child_by_field_name("name").and_then(|n| cx.def_named_at(n));
        for attr in route_attributes(cx, m) {
            let Some(path) = attribute_path(cx, attr) else { continue };
            let listed = named(attr, "methods", cx.src).map(|v| string_list(v, cx.src)).unwrap_or_default();
            let methods = if listed.is_empty() { vec!["*".to_string()] } else { listed };
            provide(cx, attr, &methods, &compose(&prefix, &path), owner, "symfony");
        }
    }
}
