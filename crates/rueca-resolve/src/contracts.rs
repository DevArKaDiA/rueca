//! Contracts inside one snapshot (RFC 0006 phase 4; keys and matching in
//! `rueca_model::contract`).
//!
//! - Every `FileFacts::contracts` hint becomes a row of the contract table
//!   (`ResolvedGraph::contracts`), placed on its owner definition's node, or
//!   on the file node when it has no owner (or the owner is out of range).
//! - **Handlers in other files** (`ContractHint::handler`; PHP: Laravel
//!   `'Controller@method'`, `[Controller::class, 'method']`). The row goes
//!   on the method the name resolves to (own or inherited), on the class
//!   when it has no such method (one from a vendor trait), else stays on
//!   the owner; its file and span stay those of the route declaration. A
//!   `REFERENCES` edge (`Contract`, 0.9) links the declaration's owner to
//!   the handler.
//! - **Mounts** (`FileFacts::mounts`, `RouteMount`). The routes of a file
//!   another file mounts get the mount's path prefix, and their relative
//!   handlers its namespace; mounts chain (a route file that includes
//!   another inside a group), and a file mounted twice gets one row per
//!   prefix. A file nothing mounts keeps its paths (`/api` first for a
//!   Laravel `routes/api.php`, the framework's default) and an unknown
//!   namespace: a relative handler then resolves as written, else as the
//!   only class whose qualified name ends with it. A handler under a
//!   namespace that is not literal resolves to nothing.
//! - A service marker `S/*` (`rueca_model::contract::ANY_METHOD`) on a
//!   type is no row: it becomes one `Provides` row `S/<Method>` per method
//!   of the type (in any file of its package) shaped like an RPC handler —
//!   exported, a `context.Context` and a pointer parameter or a
//!   `<S>_<Method>Server` stream, no `CallOption` (Go servers split over
//!   files). Rows are deduplicated by (node, side, kind, key), and a
//!   node's `*/<Method>` provider row is dropped when the node also
//!   provides `<S>/<Method>`.
//! - Edges, all `Strategy::Contract`:
//!   - `Consumes` → `Provides` from code (a route handler): `CALLS`;
//!   - `Consumes` → `Provides` from a spec (an OpenAPI `Route`, a `.proto`
//!     `RpcMethod`; framework in `SPEC_FRAMEWORKS`): `CALLS`;
//!   - `Provides` from code → `Provides` from a spec whose key matches (the
//!     spec as provider): `IMPLEMENTS`.
//!
//!   Spec-to-spec and code-to-code providers never link. Code and spec
//!   providers are matched separately: a consumer that reaches a handler and
//!   the spec operation it implements is not ambiguous.
//! - Confidence: the best `MatchQuality` among the providers of one group
//!   (exact 0.9, template 0.85, method wildcard 0.7); when several distinct
//!   provider nodes share that best quality, each edge gets
//!   `AMBIGUOUS_CONFIDENCE` (0.5). Evidence: the consumer's span; for
//!   `IMPLEMENTS`, the handler's hint span.
//! - Providers that are tests or in test files
//!   (`rueca_model::contract::is_test_source`: a fake sidecar under
//!   `tests/`, a fake server in a `_test.go` file) keep their rows but are
//!   not match candidates, as in the organization linker.
//! - A node never links to itself; edges are deduplicated by
//!   `(src, dst, kind)` like every resolver edge. Consumers that match
//!   nothing get no edge (they stay in the table, dangling).

use rueca_model::contract::{
    AMBIGUOUS_CONFIDENCE, ANY_METHOD, ANY_SERVICE, HandlerRef, RouteMount, http_key, is_test_source,
    match_bucket as bucket, match_confidence, rpc_key, truncate_raw,
};
use rueca_model::{ContractHint, ContractKind, ContractRow, ContractSide};

use super::*;

/// One contract edge to add: `(src, dst, kind, meta)`.
pub(crate) type ContractEdge = (NodeId, NodeId, EdgeKind, EdgeMeta);

/// Where the routes of a mounted file live: the path prefix and handler
/// namespace of the `RouteMount`s that lead to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MountCtx {
    prefix: String,
    /// Empty = none; `None` = unknown (not literal, or nothing mounts the
    /// file).
    namespace: Option<String>,
}

impl MountCtx {
    /// This context extended by mount `m`: prefixes joined, namespaces
    /// merged as Laravel does (one starting with `\` replaces the outer).
    fn under(self, m: &RouteMount) -> MountCtx {
        let join = |a: &str, b: &str, sep: &str| {
            let parts: Vec<&str> = [a, b].into_iter().filter(|p| !p.is_empty()).collect();
            parts.join(sep)
        };
        let prefix = join(self.prefix.trim_matches('/'), m.prefix.trim_matches('/'), "/");
        let namespace = match (self.namespace, m.namespace.as_deref()) {
            (_, None) | (None, _) => None,
            (Some(_), Some(n)) if n.starts_with('\\') => Some(n.trim_matches('\\').to_string()),
            (Some(outer), Some(n)) => Some(join(&outer, n, "\\")),
        };
        MountCtx { prefix, namespace }
    }
}

/// The row of hint `h` of file `i` on `node` with `key`.
fn hint_row(i: usize, h: &ContractHint, node: NodeId, key: String) -> ContractRow {
    ContractRow {
        node,
        side: h.side,
        kind: h.kind,
        key,
        raw: h.raw.clone(),
        file: i as FileId,
        span: h.span,
        framework: h.framework.clone(),
    }
}

/// Contexts kept for one file (a route file mounted under several
/// prefixes gets one row per prefix).
const MAX_MOUNT_CONTEXTS: usize = 8;

/// Mounts followed from a file to the one that mounts it.
const MAX_MOUNT_DEPTH: usize = 4;

/// Mounted file → the files mounting it, with the mount.
type Mounts<'a> = HashMap<FileId, Vec<(FileId, &'a RouteMount)>>;

impl<'a> Resolver<'a> {
    /// The contract table: every hint of every file, in file then hint
    /// order, on its handler's node, else its owner's (else the file
    /// node); service markers expanded and mounts applied (see the module
    /// docs). Also the `REFERENCES` edges from a route declaration to the
    /// handler it names.
    pub(crate) fn contract_rows(&self) -> (Vec<ContractRow>, Vec<ContractEdge>) {
        let mounts = self.route_mounts();
        let mut out = (Vec::new(), Vec::new());
        for (i, f) in self.files.iter().enumerate() {
            let Some(facts) = f.facts.as_ref() else { continue };
            let mut contexts: Option<Vec<MountCtx>> = None;
            for h in &facts.contracts {
                let routed = h.side == ContractSide::Provides && h.kind == ContractKind::Http;
                if routed && service_marker(h).is_none() {
                    let contexts = contexts.get_or_insert_with(|| self.mount_contexts(i as FileId, &mounts, 0));
                    // The `/api` of an unmounted `routes/api.php` is Laravel's.
                    let plain = !mounts.contains_key(&(i as FileId)) && h.framework != "laravel";
                    self.route_rows(i, h, contexts, plain, &mut out);
                } else {
                    self.hint_rows(i, h, &mut out.0);
                }
            }
        }
        let (mut rows, edges) = out;
        let mut seen = HashSet::new();
        rows.retain(|r| seen.insert((r.node, r.side, r.kind, r.key.clone())));
        drop_known_services(&mut rows);
        (rows, edges)
    }

    /// The node a hint of file `i` is declared on: its owner, else the file.
    fn hint_site(&self, i: usize, h: &ContractHint) -> NodeId {
        let owner = h.owner.and_then(|o| self.def_node[i].get(o as usize).copied());
        owner.unwrap_or(self.file_node[i])
    }

    /// The rows of a hint that is no HTTP route: one on its site, or the
    /// served methods of a service marker.
    fn hint_rows(&self, i: usize, h: &ContractHint, rows: &mut Vec<ContractRow>) {
        match service_marker(h) {
            Some(svc) => {
                let owner = h.owner.and_then(|o| self.def_node[i].get(o as usize).copied());
                rows.extend(owner.into_iter().flat_map(|ty| self.served_rows(ty, svc, &h.framework)));
            }
            None => rows.push(hint_row(i, h, self.hint_site(i, h), h.key.clone())),
        }
    }

    /// The rows of an HTTP route of file `i`, one per mount context: on
    /// its handler when it names one that resolves (with a `REFERENCES`
    /// edge from the declaration), under the context's prefix (`plain`:
    /// without it).
    fn route_rows(
        &self,
        i: usize,
        h: &ContractHint,
        contexts: &[MountCtx],
        plain: bool,
        (rows, edges): &mut (Vec<ContractRow>, Vec<ContractEdge>),
    ) {
        let site = self.hint_site(i, h);
        for cx in contexts {
            let handler = h.handler.as_ref().and_then(|r| self.route_handler(i as FileId, r, cx));
            if let Some(target) = handler.filter(|&t| t != site) {
                let meta =
                    EdgeMeta { confidence: 0.9, strategy: Strategy::Contract, evidence: Some((i as FileId, h.span)) };
                edges.push((site, target, EdgeKind::References, meta));
            }
            let prefix = if plain { "" } else { cx.prefix.as_str() };
            rows.push(hint_row(i, h, handler.unwrap_or(site), mounted_key(prefix, &h.key)));
        }
    }

    /// Every resolvable [`RouteMount`] of the snapshot, by mounted file.
    fn route_mounts(&self) -> Mounts<'a> {
        let mut out = Mounts::new();
        let files: &'a [FileInput] = self.files;
        for (i, f) in files.iter().enumerate() {
            for m in f.facts.as_ref().map_or(&[][..], |facts| facts.mounts.as_slice()) {
                if let Some(target) = self.mount_target(i as FileId, m).filter(|&t| t != i as FileId) {
                    out.entry(target).or_default().push((i as FileId, m));
                }
            }
        }
        out
    }

    /// The file a mount names: a path import of the mounting file, or
    /// (`from_root`) the path under the nearest directory above the
    /// mounting file that holds it.
    fn mount_target(&self, f: FileId, m: &RouteMount) -> Option<FileId> {
        if !m.from_root {
            return self.resolve_module(f, 0, &m.target);
        }
        let mut dir = parent_dir(&self.files[f as usize].path);
        loop {
            let path = dir.map_or_else(|| m.target.clone(), |d| format!("{d}/{}", m.target));
            if let Some(id) = self.file_id(&path) {
                return Some(id);
            }
            dir = parent_dir(dir?);
        }
    }

    /// Where the routes of `f` live: one context per chain of mounts that
    /// leads to it (prefixes and namespaces composed, outer first). A file
    /// nothing mounts has one context with an unknown namespace, under
    /// `/api` when it is a Laravel `routes/api.php`.
    fn mount_contexts(&self, f: FileId, mounts: &Mounts<'a>, depth: usize) -> Vec<MountCtx> {
        let incoming = mounts.get(&f).map_or(&[][..], |v| v.as_slice());
        if incoming.is_empty() || depth >= MAX_MOUNT_DEPTH {
            let path = &self.files[f as usize].path;
            let api = self.is_php(f) && (path == "routes/api.php" || path.ends_with("/routes/api.php"));
            return vec![MountCtx { prefix: if api { "api".into() } else { String::new() }, namespace: None }];
        }
        let mut out: Vec<MountCtx> = Vec::new();
        for &(from, m) in incoming {
            // The mounting file's own context: a route file has one even
            // when nothing mounts it; a provider has none.
            let facts = self.files[from as usize].facts.as_ref();
            let routes = facts.is_some_and(|x| x.contracts.iter().any(|h| h.side == ContractSide::Provides));
            let outer = match routes || mounts.contains_key(&from) {
                true => self.mount_contexts(from, mounts, depth + 1),
                false => vec![MountCtx { prefix: String::new(), namespace: Some(String::new()) }],
            };
            for cx in outer.into_iter().map(|o| o.under(m)) {
                if !out.contains(&cx) && out.len() < MAX_MOUNT_CONTEXTS {
                    out.push(cx);
                }
            }
        }
        out
    }

    /// The node of the handler a route names (PHP: `Class::method`): the
    /// method, own or inherited; the class when it has no such method (one
    /// from a vendor trait). A fully qualified name is looked up as is; a
    /// relative one under the mount's namespace, or, when that is unknown,
    /// as written and then as the only class whose name ends with it.
    fn route_handler(&self, f: FileId, handler: &HandlerRef, cx: &MountCtx) -> Option<NodeId> {
        if !self.is_php(f) {
            return None;
        }
        let (class, method) = handler.name.rsplit_once("::")?;
        let exact = |fqn: &str| Self::php_pick(&self.php.types, &fqn.to_lowercase(), &self.nodes);
        let class = match (handler.relative, cx.namespace.as_deref()) {
            (false, _) | (true, Some("")) => exact(class)?,
            (true, Some(ns)) => exact(&format!("{ns}\\{class}"))?,
            (true, None) => exact(class).or_else(|| self.php_class_by_suffix(class))?,
        };
        Some(self.find_member(class, method, Want::Call).map_or(class, |(m, _)| m))
    }

    /// The only PHP class whose fully qualified name ends with `\<name>`.
    fn php_class_by_suffix(&self, name: &str) -> Option<NodeId> {
        let suffix = format!("\\{}", name.to_lowercase());
        let mut found = self.php.types.keys().filter(|k| k.ends_with(&suffix));
        let key = found.next()?;
        found.next().is_none().then(|| Self::php_pick(&self.php.types, key, &self.nodes)).flatten()
    }

    /// The rows of a type `ty` serving service `svc`: its handler-shaped
    /// methods.
    fn served_rows(&self, ty: NodeId, svc: &str, framework: &str) -> Vec<ContractRow> {
        let Some(members) = self.members.get(&ty) else { return Vec::new() };
        let methods = members.iter().filter_map(|(name, slots)| Some((name.as_str(), slots.callable?)));
        methods
            .filter_map(|(name, m)| {
                let node = &self.nodes[m as usize];
                let signature = node.signature.as_deref().filter(|s| handler_shaped(name, s))?;
                (node.label == Label::Method).then_some(())?;
                Some(ContractRow {
                    node: m,
                    side: ContractSide::Provides,
                    kind: ContractKind::Rpc,
                    key: rpc_key("", svc, name),
                    raw: truncate_raw(signature),
                    file: node.file?,
                    span: node.span?,
                    framework: framework.to_string(),
                })
            })
            .collect()
    }

    /// Per row of `rows`: whether its node is a test or in a test file
    /// (not a match candidate).
    pub(crate) fn contract_test_rows(&self, rows: &[ContractRow]) -> Vec<bool> {
        rows.iter()
            .map(|r| self.nodes[r.node as usize].is_test || is_test_source(&self.files[r.file as usize].path))
            .collect()
    }
}

/// The HTTP key of a route under a mount prefix.
fn mounted_key(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        return key.to_string();
    }
    let Some((method, path)) = key.split_once(' ') else { return key.to_string() };
    http_key(Some(method), &format!("/{prefix}{path}")).unwrap_or_else(|| key.to_string())
}

/// Drops the `*/<Method>` provider rows of a node that also provides
/// `<S>/<Method>` (a method shaped like a handler in its own file whose
/// service the marker of its type tells).
fn drop_known_services(rows: &mut Vec<ContractRow>) {
    let method = |r: &ContractRow| r.key.rsplit_once('/').map(|(s, m)| (s == ANY_SERVICE, m.to_string()));
    let provides = |r: &ContractRow| r.kind == ContractKind::Rpc && r.side == ContractSide::Provides;
    let known: HashSet<(NodeId, String)> = rows
        .iter()
        .filter(|r| provides(r))
        .filter_map(|r| method(r).filter(|(any, _)| !any).map(|(_, m)| (r.node, m)))
        .collect();
    rows.retain(|r| !(provides(r) && method(r).is_some_and(|(any, m)| any && known.contains(&(r.node, m)))));
}

/// The service of a marker hint `S/*`, else `None`.
fn service_marker(h: &ContractHint) -> Option<&str> {
    let (svc, method) = h.key.rsplit_once('/')?;
    (h.kind == ContractKind::Rpc && h.side == ContractSide::Provides && method == ANY_METHOD).then_some(svc)
}

/// Whether a method named `name` with signature `signature` looks like an
/// RPC handler (see the module docs): exported, no `CallOption`, and its
/// parameters hold a context and a pointer, or a `<S>_<Method>Server` /
/// `…StreamingServer[…]` stream.
fn handler_shaped(name: &str, signature: &str) -> bool {
    let exported = name.chars().next().is_some_and(char::is_uppercase);
    let Some(params) = params_of(name, signature) else { return false };
    let unary = params.contains("context.Context") && params.contains('*');
    let stream = params.contains(&format!("_{name}Server")) || params.contains("StreamingServer[");
    exported && !params.contains("CallOption") && (unary || stream)
}

/// The parameter list of method `name` in `signature` (`func (r T) Name(…) …`).
fn params_of<'s>(name: &str, signature: &'s str) -> Option<&'s str> {
    let start = signature.find(&format!("{name}("))? + name.len() + 1;
    let mut depth = 1;
    for (i, c) in signature[start..].char_indices() {
        depth += match c {
            '(' => 1,
            ')' => -1,
            _ => 0,
        };
        if depth == 0 {
            return Some(&signature[start..start + i]);
        }
    }
    None
}

/// Provider rows (indexes into the table) by [`bucket`].
type Providers = HashMap<(ContractKind, String), Vec<usize>>;

/// Code and spec providers of a table, bucketed; rows flagged in `test`
/// are left out.
fn providers(rows: &[ContractRow], test: &[bool]) -> (Providers, Providers) {
    let (mut code, mut spec) = (Providers::new(), Providers::new());
    let candidate =
        |i: usize, r: &ContractRow| r.side == ContractSide::Provides && !test.get(i).copied().unwrap_or(false);
    for (i, r) in rows.iter().enumerate().filter(|(i, r)| candidate(*i, r)) {
        let group = if r.is_spec() { &mut spec } else { &mut code };
        group.entry(bucket(r.kind, &r.key)).or_default().push(i);
    }
    (code, spec)
}

/// Distinct provider nodes matching `key` with the best quality, and that
/// quality's edge confidence (ambiguity applied). Excludes `exclude` (the
/// row's own node).
fn best_matches(
    rows: &[ContractRow],
    group: &Providers,
    kind: ContractKind,
    key: &str,
    exclude: NodeId,
) -> (Vec<NodeId>, f32) {
    let candidates = group
        .get(&bucket(kind, key))
        .into_iter()
        .flatten()
        .map(|&p| &rows[p])
        .filter(|p| p.node != exclude)
        .map(|p| (p.node, p.key.as_str()));
    let (nodes, best) = rueca_model::contract::best_matches(kind, key, candidates);
    let confidence = best.map_or(AMBIGUOUS_CONFIDENCE, |q| match_confidence(q, nodes.len()));
    (nodes, confidence)
}

/// The in-snapshot contract edges of a contract table (see the module
/// docs); `test[i]` flags row `i` as a test provider.
pub(crate) fn contract_edges(rows: &[ContractRow], test: &[bool]) -> Vec<ContractEdge> {
    let (code, spec) = providers(rows, test);
    let mut out = Vec::new();
    let both = [&code, &spec];
    for r in rows {
        let (groups, kind) = match r.side {
            ContractSide::Consumes => (&both[..], EdgeKind::Calls),
            ContractSide::Provides if !r.is_spec() => (&both[1..], EdgeKind::Implements),
            ContractSide::Provides => continue,
        };
        for group in groups {
            let (nodes, confidence) = best_matches(rows, group, r.kind, &r.key, r.node);
            let meta = EdgeMeta { confidence, strategy: Strategy::Contract, evidence: Some((r.file, r.span)) };
            out.extend(nodes.into_iter().map(|dst| (r.node, dst, kind, meta)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(node: NodeId, side: ContractSide, key: &str, framework: &str) -> ContractRow {
        ContractRow {
            node,
            side,
            kind: ContractKind::Http,
            key: key.into(),
            raw: key.into(),
            file: 0,
            span: Span { start_byte: node, end_byte: node + 1, ..Span::default() },
            framework: framework.into(),
        }
    }

    fn edges(rows: &[ContractRow]) -> Vec<(NodeId, NodeId, EdgeKind, f32)> {
        let mut v: Vec<_> = contract_edges(rows, &[]).into_iter().map(|(s, d, k, m)| (s, d, k, m.confidence)).collect();
        v.sort_by_key(|a| (a.0, a.1, a.2));
        v
    }

    #[test]
    fn exact_template_and_wildcard() {
        use ContractSide::*;
        let rows = [
            row(1, Provides, "GET /users/{}", "flask"),
            row(2, Consumes, "GET /users/{}", "requests"),
            row(3, Consumes, "GET /users/42", "requests"),
            row(4, Consumes, "* /users/7", "requests"),
        ];
        assert_eq!(
            edges(&rows),
            vec![(2, 1, EdgeKind::Calls, 0.9), (3, 1, EdgeKind::Calls, 0.85), (4, 1, EdgeKind::Calls, 0.7)]
        );
    }

    #[test]
    fn best_quality_wins_then_ambiguity() {
        use ContractSide::*;
        let rows = [
            row(1, Provides, "GET /users/{}", "flask"),
            row(2, Provides, "GET /users/me", "flask"),
            row(3, Consumes, "GET /users/me", "fetch"),
            row(4, Provides, "GET /items/{}", "express"),
            row(5, Provides, "GET /items/{}", "express"),
            row(6, Consumes, "GET /items/9", "fetch"),
            // Two hints of one handler are one provider node.
            row(7, Provides, "GET /a", "flask"),
            row(7, Provides, "* /a", "flask"),
            row(8, Consumes, "GET /a", "fetch"),
        ];
        assert_eq!(
            edges(&rows),
            vec![
                (3, 2, EdgeKind::Calls, 0.9),
                (6, 4, EdgeKind::Calls, 0.5),
                (6, 5, EdgeKind::Calls, 0.5),
                (8, 7, EdgeKind::Calls, 0.9),
            ]
        );
    }

    #[test]
    fn implements_and_spec_calls() {
        use ContractSide::*;
        let rows = [
            row(1, Provides, "GET /users/{}", "openapi"),
            row(2, Provides, "GET /users/{}", "flask"),
            row(3, Consumes, "GET /users/5", "requests"),
            row(4, Provides, "GET /users/{}", "proto"),
        ];
        // The consumer reaches the handler and both spec operations (two
        // spec nodes: ambiguous among specs, not against the handler).
        assert_eq!(
            edges(&rows),
            vec![
                (2, 1, EdgeKind::Implements, 0.5),
                (2, 4, EdgeKind::Implements, 0.5),
                (3, 1, EdgeKind::Calls, 0.5),
                (3, 2, EdgeKind::Calls, 0.85),
                (3, 4, EdgeKind::Calls, 0.5),
            ]
        );
        let rows = [row(1, Provides, "GET /users/{}", "openapi"), row(2, Provides, "GET /users/{}", "flask")];
        let e = contract_edges(&rows, &[]);
        assert_eq!(e.len(), 1);
        let (src, dst, kind, meta) = e[0];
        assert_eq!(
            (src, dst, kind, meta.confidence, meta.strategy),
            (2, 1, EdgeKind::Implements, 0.9, Strategy::Contract)
        );
        assert_eq!(meta.evidence, Some((0, rows[1].span)));
    }

    #[test]
    fn dangling_self_and_same_side() {
        use ContractSide::*;
        let rows = [
            row(1, Consumes, "GET /nowhere", "fetch"),
            row(2, Provides, "GET /a", "flask"),
            row(2, Consumes, "GET /a", "fetch"),
            row(3, Provides, "GET /b", "flask"),
            row(4, Provides, "GET /b", "flask"),
            row(5, Provides, "GET /c", "openapi"),
            row(6, Provides, "GET /c", "proto"),
            row(7, Consumes, "POST /b", "fetch"),
        ];
        assert_eq!(edges(&rows), vec![]);
    }

    #[test]
    fn rpc_package_wildcard() {
        let mut p = row(1, ContractSide::Provides, "helloworld.Greeter/SayHello", "proto");
        p.kind = ContractKind::Rpc;
        let mut c = row(2, ContractSide::Consumes, "Greeter/SayHello", "grpc-python");
        c.kind = ContractKind::Rpc;
        let mut h = row(3, ContractSide::Provides, "Greeter/SayHello", "grpc-python");
        h.kind = ContractKind::Rpc;
        assert_eq!(
            edges(&[p, c, h]),
            vec![(2, 1, EdgeKind::Calls, 0.85), (2, 3, EdgeKind::Calls, 0.9), (3, 1, EdgeKind::Implements, 0.85)]
        );
    }

    #[test]
    fn test_providers_are_not_candidates() {
        use ContractSide::*;
        let rpc = |node, side, key: &str, framework: &str| {
            let mut r = row(node, side, key, framework);
            r.kind = ContractKind::Rpc;
            r
        };
        let rows = [
            rpc(1, Provides, "Dapr/GetState", "grpc-python"),
            rpc(2, Provides, "*/GetState", "grpc-go"),
            rpc(3, Consumes, "Dapr/GetState", "grpc-python"),
        ];
        // The fake sidecar (row 0, an exact match) would win over the
        // server (a method wildcard); flagged as a test, it is skipped and
        // keeps its row.
        assert_eq!(edges(&rows), vec![(3, 1, EdgeKind::Calls, 0.9)]);
        let mut v: Vec<_> = contract_edges(&rows, &[true, false, false])
            .into_iter()
            .map(|(s, d, k, m)| (s, d, k, m.confidence))
            .collect();
        v.sort_by_key(|a| (a.0, a.1));
        assert_eq!(v, vec![(3, 2, EdgeKind::Calls, 0.7)]);
    }

    #[test]
    fn known_services_replace_wildcards() {
        let rpc = |node, key: &str| {
            let mut r = row(node, ContractSide::Provides, key, "grpc-go");
            r.kind = ContractKind::Rpc;
            r
        };
        let mut rows = vec![rpc(1, "*/Get"), rpc(1, "Store/Get"), rpc(2, "*/Get"), rpc(1, "*/Put")];
        drop_known_services(&mut rows);
        let keys: Vec<(NodeId, &str)> = rows.iter().map(|r| (r.node, r.key.as_str())).collect();
        assert_eq!(keys, [(1, "Store/Get"), (2, "*/Get"), (1, "*/Put")]);
        assert!(handler_shaped("Get", "func (s *Server) Get(ctx context.Context, in *pb.GetRequest) (*pb.X, error)"));
        assert!(handler_shaped("Watch", "func (s *Server) Watch(stream pb.Store_WatchServer) error"));
        assert!(!handler_shaped("Start", "func (s *Server) Start(ctx context.Context) error"));
        assert!(!handler_shaped("get", "func (s *Server) get(ctx context.Context, in *pb.X) error"));
        assert!(!handler_shaped(
            "Get",
            "func (c *client) Get(ctx context.Context, in *pb.X, opts ...grpc.CallOption) (*pb.Y, error)"
        ));
    }
}
