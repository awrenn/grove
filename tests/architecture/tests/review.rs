//! Fast checks for review regressions. These inspect syntax, not expanded macros
//! or callees. The request-count and contention tests exercise runtime behavior.
use std::{collections::BTreeMap, fs, path::Path};
use syn::{
    visit::{self, Visit},
    Attribute, Expr, Pat, Stmt,
};

fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || a.path().is_ident("cfg") && a.parse_args::<syn::Ident>().is_ok_and(|i| i == "test")
    })
}

#[derive(Default)]
struct Review {
    path: String,
    function: String,
    guards: Vec<String>,
    lists: BTreeMap<String, usize>,
    problems: Vec<String>,
}

fn lock(expr: &Expr) -> bool {
    match expr {
        Expr::Await(e) => lock(&e.base),
        Expr::Try(e) => lock(&e.expr),
        Expr::MethodCall(e) => match e.method.to_string().as_str() {
            "lock" | "try_lock" | "blocking_lock" => e.args.is_empty(),
            "unwrap" | "expect" | "unwrap_or_else" => lock(&e.receiver),
            _ => false,
        },
        _ => false,
    }
}

impl Review {
    fn reject(&mut self, message: &str) {
        self.problems
            .push(format!("{}::{}: {message}", self.path, self.function));
    }

    fn check_list(&mut self, method: &str) {
        // Explicit user listings, recovery and identity-scoped metadata lookups.
        // A new caller needs review for scope, pagination and cost.
        let budget = match (self.path.as_str(), self.function.as_str(), method) {
            // Agents, live runs, one history page, schedules.
            ("human/access.rs", "fleet", "list") => 4,
            ("api.rs", "list_agents" | "list_schedules", "list")
            | ("human/fleet.rs", "history", "list")
            | ("revision.rs", "retained", "list_metadata") => 1,
            _ => 0,
        };
        let key = format!("{}::{}::{method}", self.path, self.function);
        let count = self.lists.entry(key).or_default();
        *count += 1;
        if *count > budget {
            self.reject("unexpected collection read; use a keyed lookup or review its bounds");
        }
    }
}

impl<'a> Visit<'a> for Review {
    fn visit_item_mod(&mut self, m: &'a syn::ItemMod) {
        if !test_only(&m.attrs) {
            visit::visit_item_mod(self, m);
        }
    }

    fn visit_item_fn(&mut self, f: &'a syn::ItemFn) {
        if test_only(&f.attrs) {
            return;
        }
        let old = std::mem::replace(&mut self.function, f.sig.ident.to_string());
        self.visit_block(&f.block);
        self.function = old;
    }

    fn visit_impl_item_fn(&mut self, f: &'a syn::ImplItemFn) {
        if test_only(&f.attrs) {
            return;
        }
        let old = std::mem::replace(&mut self.function, f.sig.ident.to_string());
        self.visit_block(&f.block);
        self.function = old;
    }

    fn visit_block(&mut self, b: &'a syn::Block) {
        let outer = self.guards.clone();
        for stmt in &b.stmts {
            self.visit_stmt(stmt);
            match stmt {
                Stmt::Local(l) if l.init.as_ref().is_some_and(|i| lock(&i.expr)) => {
                    if let Pat::Ident(p) = &l.pat {
                        // A single adapter owns a serial request/reply stream.
                        // Interleaving calls could deliver another caller's response.
                        let stream = self.path == "adapter.rs"
                            && self.function == "call"
                            && matches!(&*l.init.as_ref().unwrap().expr, Expr::Await(a)
                                if matches!(&*a.base, Expr::MethodCall(m)
                                    if matches!(&*m.receiver, Expr::Path(r) if r.path.is_ident("slot"))));
                        if !stream {
                            self.guards.push(p.ident.to_string());
                        }
                    }
                }
                Stmt::Expr(Expr::Call(c), _) if matches!(&*c.func, Expr::Path(p) if p.path.is_ident("drop")) => {
                    if let Some(Expr::Path(p)) = c.args.first() {
                        self.guards.retain(|g| !p.path.is_ident(g.as_str()));
                    }
                }
                _ => (),
            }
        }
        self.guards = outer;
    }

    fn visit_expr_await(&mut self, e: &'a syn::ExprAwait) {
        if let Some(name) = self.guards.last() {
            self.reject(&format!(
                "await while holding {name}; release the shared guard first"
            ));
        }
        visit::visit_expr_await(self, e);
    }

    fn visit_expr_call(&mut self, e: &'a syn::ExprCall) {
        if !self.guards.is_empty() {
            if let Expr::Path(p) = &*e.func {
                let mut segments = p.path.segments.iter().rev();
                if let (Some(op), Some(module)) = (segments.next(), segments.next()) {
                    if module.ident == "fs"
                        || (module.ident == "File"
                            && matches!(op.ident.to_string().as_str(), "open" | "create"))
                    {
                        self.reject("filesystem I/O while holding a shared guard");
                    }
                }
            }
        }
        visit::visit_expr_call(self, e);
    }

    fn visit_lit_str(&mut self, s: &'a syn::LitStr) {
        let value = s.value().to_ascii_lowercase();
        if value == "kubectl" || value.ends_with("/kubectl") || value.contains("pods/exec") {
            self.reject("use the typed API instead of shelling into pods");
        }
        if value
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|w| w == ["alter", "table"])
        {
            self.reject("initialize the current schema without an upgrade path");
        }
    }

    fn visit_expr_method_call(&mut self, e: &'a syn::ExprMethodCall) {
        let method = e.method.to_string();
        match method.as_str() {
            "list" | "list_metadata" if e.args.len() == 1 => self.check_list(&method),
            "exec" | "attach" | "portforward" if e.args.len() >= 2 => {
                self.reject("unexpected pod transport")
            }
            "iter" | "values" | "keys"
                if matches!(self.function.as_str(), "execute" | "rpc")
                    && matches!(&*e.receiver, Expr::Field(f) if matches!(&f.member,syn::Member::Named(n) if n=="catalog")) =>
            {
                self.reject("catalog scan on tool dispatch")
            }
            _ => (),
        }
        visit::visit_expr_method_call(self, e);
    }
}

fn scan(root: &Path, dir: &Path, review: &mut Review) {
    for item in fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if name == "tests" || name == "tests.rs" || name.ends_with("_test.rs") {
            continue;
        }
        if path.is_dir() {
            scan(root, &path, review);
            continue;
        }
        if path.extension().is_none_or(|x| x != "rs") {
            continue;
        }
        review.path = path
            .strip_prefix(root)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        if review.path == "watch/recovery.rs" {
            continue;
        } // opt-in live relist benchmark
        let file = syn::parse_file(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        review.visit_file(&file);
    }
}

#[test]
fn routine_work_stays_local() {
    let mut review = Review::default();
    for root in ["../../agent-operator/controller/src", "../../tools/src"] {
        scan(Path::new(root), Path::new(root), &mut review);
    }
    assert!(review.problems.is_empty(), "{}", review.problems.join("\n"));
}

#[test]
fn flags_regressions_and_accepts_scoped_guards() {
    let mut review = Review::default();
    review.visit_file(&syn::parse_quote! {
        async fn execute(){
            let guard=db.lock().await;
            agents.list(&params).await;
            std::fs::read(path);
            drop(guard);
            client.get(key).await;
            s.catalog.values();
            pods.exec(name, args, opts);
        }
        #[cfg(test)] mod fixtures {fn setup(){pods.list(&params);}}
    });
    for reason in [
        "collection read",
        "filesystem I/O",
        "await while",
        "catalog scan",
        "pod transport",
    ] {
        assert!(
            review.problems.iter().any(|p| p.contains(reason)),
            "{reason}"
        );
    }
    assert_eq!(review.problems.len(), 5, "{:?}", review.problems);
}

#[test]
fn adapter_exemption_only_covers_its_serial_stream() {
    let mut review = Review {
        path: "adapter.rs".into(),
        ..Default::default()
    };
    review.visit_file(&syn::parse_quote! {
        async fn call() {
            let guard = slot.lock().await;
            stream.read().await;
            let other = db.lock().await;
            stream.read().await;
        }
    });
    assert_eq!(review.problems.len(), 1);
    assert!(review.problems[0].contains("holding other"));
}
