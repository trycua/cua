// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Parse once per script. Erase only type spans, preserving stack line numbers.
//! The installed JS methods and both validation passes use the advertised .d.ts.

use oxc_allocator::Allocator;
use oxc_ast::{ast::*, AstKind};
use oxc_ast_visit::{walk, Visit};
use oxc_parser::{ParseOptions, Parser};
use oxc_span::{GetSpan, SourceType, Span};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::LazyLock};

const DECLARATIONS: &str = include_str!("contract.d.ts");
pub(super) fn contract() -> &'static str {
    DECLARATIONS.splitn(3, '\n').nth(2).unwrap()
}

#[derive(Default, Clone)]
struct Options(BTreeMap<&'static str, Options>);

impl Options {
    fn from_type(ty: &TSType<'_>, aliases: &BTreeMap<&str, Self>) -> Self {
        match ty {
            TSType::TSTypeLiteral(literal) => Self(
                literal
                    .members
                    .iter()
                    .map(|field| {
                        let TSSignature::TSPropertySignature(p) = field else {
                            unreachable!()
                        };
                        (
                            p.key.span().source_text(DECLARATIONS),
                            Self::from_type(
                                &p.type_annotation.as_ref().unwrap().type_annotation,
                                aliases,
                            ),
                        )
                    })
                    .collect(),
            ),
            TSType::TSUnionType(union) => Self(
                union
                    .types
                    .iter()
                    .flat_map(|ty| Self::from_type(ty, aliases).0)
                    .collect(),
            ),
            TSType::TSIntersectionType(parts) => Self(
                parts
                    .types
                    .iter()
                    .flat_map(|ty| Self::from_type(ty, aliases).0)
                    .collect(),
            ),
            TSType::TSTypeReference(r) => aliases
                .get(r.type_name.span().source_text(DECLARATIONS))
                .cloned()
                .unwrap_or_default(),
            _ => Self::default(),
        }
    }

    fn field(&self, key: &str) -> Result<&Self, String> {
        self.0.get(key).ok_or_else(|| {
            format!(
                "unknown option '{key}', expected {}",
                self.0.keys().copied().collect::<Vec<_>>().join(", ")
            )
        })
    }

    fn check(&self, value: &Value) -> Result<(), String> {
        if let Some(object) = value.as_object() {
            for (key, value) in object {
                self.field(key)?.check(value)?;
            }
        }
        Ok(())
    }
}

struct Method {
    owner: &'static str,
    required: usize,
    params: Vec<Options>,
    win: bool,
}

struct Api {
    methods: BTreeMap<&'static str, Method>,
    properties: BTreeMap<&'static str, BTreeMap<&'static str, &'static str>>,
    factory: String,
}

static API: LazyLock<Api> = LazyLock::new(|| {
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, DECLARATIONS, SourceType::d_ts()).parse();
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let mut aliases = BTreeMap::new();
    let mut methods = BTreeMap::new();
    let mut properties = BTreeMap::new();
    let mut names = json!({});
    for statement in &parsed.program.body {
        if let Statement::TSTypeAliasDeclaration(alias) = statement {
            let opts = Options::from_type(&alias.type_annotation, &aliases);
            aliases.insert(alias.id.span.source_text(DECLARATIONS), opts);
        }
        let Statement::TSInterfaceDeclaration(interface) = statement else {
            continue;
        };
        let owner = interface.id.span.source_text(DECLARATIONS);
        let fields = properties.entry(owner).or_insert_with(BTreeMap::new);
        for member in &interface.body.body {
            if let TSSignature::TSPropertySignature(p) = member {
                fields.insert(
                    p.key.span().source_text(DECLARATIONS),
                    p.type_annotation
                        .as_ref()
                        .unwrap()
                        .type_annotation
                        .span()
                        .source_text(DECLARATIONS),
                );
            }
            let TSSignature::TSMethodSignature(m) = member else {
                continue;
            };
            let name = m.key.span().source_text(DECLARATIONS);
            let win = m
                .return_type
                .as_ref()
                .unwrap()
                .type_annotation
                .span()
                .source_text(DECLARATIONS)
                == "Win";
            names[owner][name] = json!(win);
            let method = Method {
                owner,
                required: m.params.items.iter().filter(|p| !p.optional).count(),
                params: m
                    .params
                    .items
                    .iter()
                    .map(|p| {
                        Options::from_type(
                            &p.type_annotation.as_ref().unwrap().type_annotation,
                            &aliases,
                        )
                    })
                    .collect(),
                win,
            };
            assert!(methods.insert(name, method).is_none());
        }
    }
    Api {
        methods,
        properties,
        factory: format!("({}\n)({names})", include_str!("api.js")),
    }
});

pub(super) fn factory() -> &'static str {
    &API.factory
}

// Computed properties and dynamically constructed option objects must also
// pass validation. Never pass arbitrary options through to an SDK call.
pub(super) fn validate(op: &str, receiver: bool, args: &[Value]) -> Result<(), String> {
    let method = API
        .methods
        .get(op)
        .filter(|m| (m.owner == "Win") == receiver)
        .ok_or_else(|| format!("unknown method {op}"))?;
    method.arity(args.len())?;
    for (param, value) in method.params.iter().zip(args) {
        param.check(value)?;
    }
    Ok(())
}

impl Method {
    fn arity(&self, len: usize) -> Result<(), String> {
        if (self.required..=self.params.len()).contains(&len) {
            return Ok(());
        }
        Err(format!(
            "expected {} to {} arguments, got {len}",
            self.required,
            self.params.len()
        ))
    }
}

#[derive(Clone, Copy)]
enum Binding<'a> {
    Api(&'static str),
    Literal(&'a Expression<'a>),
    Other,
}

struct Check<'s, 'a> {
    source: &'s str,
    scopes: Vec<BTreeMap<String, Binding<'a>>>,
    erase: Vec<Span>,
    error: Option<String>,
}

fn line_at(source: &str, offset: u32) -> usize {
    1 + source
        .bytes()
        .take(offset as usize)
        .filter(|b| *b == b'\n')
        .count()
}

impl<'a> Check<'_, 'a> {
    fn lookup(&self, name: &str) -> Binding<'a> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.get(name).copied())
            .unwrap_or(Binding::Other)
    }

    fn binding(
        &self,
        init: Option<&'a Expression<'a>>,
        annotation: Option<&TSTypeAnnotation<'a>>,
    ) -> Binding<'a> {
        if let Some(kind) = init.and_then(|expr| self.kind(expr)) {
            return Binding::Api(kind);
        }
        match annotation.map(|t| t.type_annotation.span().source_text(self.source)) {
            Some("Win") => return Binding::Api("Win"),
            Some("Cua") => return Binding::Api("Cua"),
            Some("Clip") => return Binding::Api("Clip"),
            _ => {}
        }
        match init.map(Expression::get_inner_expression) {
            Some(o @ Expression::ObjectExpression(_)) => Binding::Literal(o),
            Some(Expression::Identifier(id)) => self.lookup(id.name.as_str()),
            _ => Binding::Other,
        }
    }

    fn kind(&self, expr: &Expression<'_>) -> Option<&'static str> {
        match expr.get_inner_expression() {
            Expression::Identifier(i) => match self.lookup(i.name.as_str()) {
                Binding::Api(kind) => Some(kind),
                _ => None,
            },
            Expression::AwaitExpression(a) => self.kind(&a.argument),
            Expression::CallExpression(call) => {
                let (owner, name) = self.method(call)?;
                API.methods
                    .get(name)
                    .filter(|m| m.owner == owner && m.win)
                    .map(|_| "Win")
            }
            expr => {
                let member = expr.as_member_expression()?;
                let ty = API
                    .properties
                    .get(self.kind(member.object())?)?
                    .get(member.static_property_name()?.as_str()?)?;
                API.properties.get_key_value(ty).map(|(&owner, _)| owner)
            }
        }
    }

    fn method<'b>(&self, call: &CallExpression<'b>) -> Option<(&'static str, &'b str)> {
        let member = call.callee.get_inner_expression().as_member_expression()?;
        Some((
            self.kind(member.object())?,
            member.static_property_name()?.as_str()?,
        ))
    }

    fn options(
        &self,
        expr: &Expression<'_>,
        opts: &Options,
        budget: &mut u32,
    ) -> Result<(), String> {
        match expr.get_inner_expression() {
            Expression::ObjectExpression(obj) => {
                for field in &obj.properties {
                    match field {
                        ObjectPropertyKind::ObjectProperty(p) => {
                            if let Some(key) = p.key.static_name() {
                                let child =
                                    opts.field(key.as_str().ok_or("invalid option name")?)?;
                                self.options(&p.value, child, budget)?;
                            }
                        }
                        ObjectPropertyKind::SpreadProperty(p) => {
                            self.options(&p.argument, opts, budget)?
                        }
                    }
                }
            }
            Expression::Identifier(i) => {
                if let Binding::Literal(value) = self.lookup(i.name.as_str()) {
                    // Limit expansion of cycles and repeated object spreads.
                    *budget = budget.checked_sub(1).ok_or("options too complex")?;
                    self.options(value, opts, budget)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn check(&self, owner: &str, name: &str, call: &CallExpression<'_>) -> Result<(), String> {
        let Some(method) = API.methods.get(name).filter(|m| m.owner == owner) else {
            let valid = API
                .methods
                .iter()
                .filter_map(|(n, m)| (m.owner == owner).then_some(*n))
                .collect::<Vec<_>>();
            return Err(format!("unknown method, use {}", valid.join(", ")));
        };
        if call
            .arguments
            .iter()
            .all(|arg| arg.as_expression().is_some())
        {
            method.arity(call.arguments.len())?;
            for (arg, options) in call.arguments.iter().zip(&method.params) {
                self.options(arg.as_expression().unwrap(), options, &mut 32)?;
            }
        }
        Ok(())
    }

    fn error(&mut self, span: Span, owner: &str, name: &str, msg: &str) {
        self.error.get_or_insert_with(|| {
            let line = line_at(self.source, span.start);
            format!("line {line} {owner}.{name}: {msg}")
        });
    }
}

impl<'a> Visit<'a> for Check<'_, 'a> {
    fn enter_node(&mut self, node: AstKind<'a>) {
        match node {
            AstKind::BlockStatement(_)
            | AstKind::Function(_)
            | AstKind::ArrowFunctionExpression(_) => {
                self.scopes.push(BTreeMap::new());
            }
            AstKind::FormalParameter(p) => {
                if let BindingPattern::BindingIdentifier(id) = &p.pattern {
                    let binding = self.binding(None, p.type_annotation.as_deref());
                    self.scopes
                        .last_mut()
                        .unwrap()
                        .insert(id.name.to_string(), binding);
                }
            }
            AstKind::VariableDeclarator(d) => {
                if let BindingPattern::BindingIdentifier(id) = &d.id {
                    let binding = self.binding(d.init.as_ref(), d.type_annotation.as_deref());
                    self.scopes
                        .last_mut()
                        .unwrap()
                        .insert(id.name.to_string(), binding);
                    if d.definite {
                        self.erase.push(Span::new(
                            id.span.end,
                            d.type_annotation
                                .as_ref()
                                .map_or(d.span.end, |t| t.span.start),
                        ));
                    }
                }
            }
            AstKind::AssignmentExpression(d) => {
                if let AssignmentTarget::AssignmentTargetIdentifier(id) = &d.left {
                    let binding = self.binding(Some(&d.right), None);
                    if let Some(slot) = self
                        .scopes
                        .iter_mut()
                        .rev()
                        .find_map(|s| s.get_mut(id.name.as_str()))
                    {
                        *slot = binding;
                    } else {
                        self.scopes
                            .last_mut()
                            .unwrap()
                            .insert(id.name.to_string(), binding);
                    }
                }
            }
            _ => {}
        }
    }

    fn leave_node(&mut self, node: AstKind<'a>) {
        if matches!(
            node,
            AstKind::BlockStatement(_) | AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
        ) {
            self.scopes.pop();
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some((owner, name)) = self.method(call) {
            if let Err(msg) = self.check(owner, name, call) {
                self.error(call.span, owner, name, &msg);
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_member_expression(&mut self, member: &MemberExpression<'a>) {
        // Also check intermediate properties (cua.clipbord.read) and
        // method references that aren't called immediately.
        if let (Some(owner), Some(name)) = (
            self.kind(member.object()),
            member.static_property_name().and_then(|s| s.as_str()),
        ) {
            let property = API.properties[owner].contains_key(name);
            let method = API.methods.get(name).is_some_and(|m| m.owner == owner);
            if !property && !method && !matches!(name, "toString" | "valueOf" | "hasOwnProperty") {
                self.error(
                    member.span(),
                    owner,
                    name,
                    "unknown property, check the tool declaration",
                );
            }
        }
        walk::walk_member_expression(self, member);
    }

    fn visit_formal_parameter(&mut self, p: &FormalParameter<'a>) {
        if p.optional {
            self.erase.push(Span::new(
                p.pattern.span().end,
                p.type_annotation
                    .as_ref()
                    .map_or(p.span.end, |t| t.span.start),
            ));
        }
        walk::walk_formal_parameter(self, p);
    }

    fn visit_ts_type_annotation(&mut self, t: &TSTypeAnnotation<'a>) {
        self.erase.push(t.span)
    }
    fn visit_ts_type_parameter_instantiation(&mut self, t: &TSTypeParameterInstantiation<'a>) {
        self.erase.push(t.span)
    }
    fn visit_ts_type_parameter_declaration(&mut self, t: &TSTypeParameterDeclaration<'a>) {
        self.erase.push(t.span)
    }
    fn visit_ts_type_alias_declaration(&mut self, t: &TSTypeAliasDeclaration<'a>) {
        self.erase.push(t.span)
    }
    fn visit_ts_interface_declaration(&mut self, t: &TSInterfaceDeclaration<'a>) {
        self.erase.push(t.span)
    }
    fn visit_ts_non_null_expression(&mut self, t: &TSNonNullExpression<'a>) {
        self.erase
            .push(Span::new(t.expression.span().end, t.span.end));
        self.visit_expression(&t.expression);
    }
    fn visit_ts_as_expression(&mut self, t: &TSAsExpression<'a>) {
        self.erase
            .push(Span::new(t.expression.span().end, t.span.end));
        self.visit_expression(&t.expression);
    }
    fn visit_ts_satisfies_expression(&mut self, t: &TSSatisfiesExpression<'a>) {
        self.erase
            .push(Span::new(t.expression.span().end, t.span.end));
        self.visit_expression(&t.expression);
    }
    fn visit_ts_type_assertion(&mut self, t: &TSTypeAssertion<'a>) {
        self.erase
            .push(Span::new(t.span.start, t.expression.span().start));
        self.visit_expression(&t.expression);
    }
}

/// Runs on the bounded engine thread, before QuickJS can make the first call.
pub(super) fn prepare(source: &str) -> Result<String, String> {
    // Bound parser/visitor recursion independently of the QuickJS stack.
    if source.len() > 16 * 1024
        || source
            .split(|c: char| !c.is_ascii_alphabetic())
            .filter(|w| {
                matches!(
                    *w,
                    "await"
                        | "new"
                        | "void"
                        | "typeof"
                        | "delete"
                        | "yield"
                        | "keyof"
                        | "readonly"
                        | "as"
                        | "satisfies"
                        | "in"
                        | "instanceof"
                )
            })
            .count()
            > 256
        || source
            .bytes()
            .filter(|b| b"([{!=.+-*/?&|^%~<>".contains(b))
            .count()
            > 512
    {
        return Err("script too complex, split it into smaller calls".into());
    }
    let arena = Allocator::default();
    let parsed = Parser::new(&arena, source, SourceType::ts())
        .with_options(ParseOptions {
            allow_return_outside_function: true,
            ..ParseOptions::default()
        })
        .parse();
    if let Some(error) = parsed.diagnostics.into_iter().next() {
        if let Some(label) = error.labels.first() {
            let line = line_at(source, label.offset());
            return Err(format!("line {line}: invalid script: {error}"));
        }
        return Err(format!("invalid script: {error}"));
    }
    let mut check = Check {
        source,
        scopes: vec![BTreeMap::from([
            ("cua".into(), Binding::Api("Cua")),
            ("win".into(), Binding::Api("Win")),
        ])],
        erase: vec![],
        error: None,
    };
    check.visit_program(&parsed.program);
    if let Some(error) = check.error {
        return Err(error);
    }
    let mut js = source.as_bytes().to_vec();
    for span in check.erase {
        for byte in &mut js[span.start as usize..span.end as usize] {
            if !matches!(*byte, b'\r' | b'\n') {
                *byte = b' '
            }
        }
    }
    String::from_utf8(js).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_drive_api_arity_receivers_and_nested_option_keys() {
        assert!(contract().lines().count() <= 38);
        for (name, method) in &API.methods {
            assert!(
                factory().contains(&format!(r#""{name}":{}"#, method.win)),
                "{name}"
            );
            let args = vec![Value::Null; method.required];
            assert!(validate(name, method.owner != "Win", &args).is_err());
        }
        assert!(validate("snapshot", true, &[json!({"format":"png"})]).is_ok());
        assert!(validate(
            "attach",
            true,
            &[json!({"profile":{"mode":"isolated_new","approved":true}})]
        )
        .is_err());
        assert!(validate("click", true, &[json!({"name":"ok","session":"other"})]).is_err());
        assert!(validate("goto", true, &[]).is_err());
        assert!(validate("run_script", false, &[]).is_err());
    }

    #[test]
    fn erases_only_types_preserving_strings_comments_literals_and_lines() {
        let s = r#"type Point = [number, number]
interface Obj { label: string }
const p: Point = [10, 30] as const;
const f = <T>(v: T, x?: number): T => v;
const w: Win = await cua.window(42);
const obj = {label: "é: Win"} satisfies Obj;
// a: string
w.click(f<Point>(p!)); return obj.label;"#;
        let code = prepare(s).unwrap();
        assert_eq!(code.lines().count(), s.lines().count());
        assert_eq!(code.len(), s.len());
        for text in [
            "type Point",
            "interface Obj",
            " as const",
            "<T>",
            ": T",
            "satisfies",
            "p!",
            "x?",
        ] {
            assert!(!code.contains(text), "{code}");
        }
        assert!(code.contains(r#"{label: "é: Win"}"#));
        assert!(code.contains("// a: string"));
        let arena = Allocator::default();
        let parsed = Parser::new(&arena, &code, SourceType::mjs())
            .with_options(ParseOptions {
                allow_return_outside_function: true,
                ..ParseOptions::default()
            })
            .parse();
        assert!(
            parsed.diagnostics.is_empty(),
            "{:?}\n{code}",
            parsed.diagnostics
        );
    }

    #[test]
    fn rejects_errors_before_any_host_call() {
        for (source, message) in [
            ("cua.sleep(1); cua.clik(1)", "clik"),
            ("cua.apps(); cua.clipboard.put('x')", "put"),
            ("cua.apps(); cua.clipbord.write('x')", "clipbord"),
            ("cua.apps(); const click = cua.window().clcik", "clcik"),
            ("const w = await cua.window(3); w.focuss()", "focuss"),
            ("let w; w=cua.window(3); w.focuss()", "focuss"),
            (
                "const w=cua.window(); w.attach().tab('x').go('wrong')",
                "go",
            ),
            ("cua.window().click({neme:'Send'})", "neme"),
            (
                "const a = cua.window(); a.snapshot({resolution:3})",
                "resolution",
            ),
            (
                "const x = {quailty:80}; cua.window().snapshot(x)",
                "quailty",
            ),
            ("win['click'](2,{count:1,foo:true})", "foo"),
            (
                "cua.window().attach({profile:{mode:'isolated_new',grant:true}})",
                "grant",
            ),
            ("const f = (w: Win) => w.clik(1)", "clik"),
            ("function save(w: Win) {w.clik(1)}", "clik"),
            (
                "const w=cua.window(); {const w={};w.clik(1)}; w.miss()",
                "miss",
            ),
            (
                "const p={grant:true}; const o={profile:p}; cua.window().attach(o)",
                "grant",
            ),
            ("const o={...o}; cua.window().attach(o)", "complex"),
            ("cua.apps(); cua.window().type()", "arguments"),
            ("cua.sleep(10); let x = ;", "invalid script"),
            ("cua.sleep(10);\n// café\nlet x = ;", "line 3"),
        ] {
            let err = prepare(source).unwrap_err();
            assert!(err.contains(message), "{source}: {err}");
        }
        prepare("const x={click:()=>1}; return x.click()").unwrap();
        prepare("const w = cua.window(); return [w.title,w.pid,w.window_id,cua.clipboard.read()]")
            .unwrap();
        prepare("const win = {reset:()=>1}; win.reset(); const f=(x: Win)=>x.focus()").unwrap();
        prepare("const w=cua.window(); const x=w.query({role:'button'}); return x.map(r=>r.name)")
            .unwrap();
    }

    #[test]
    fn limits_recursive_syntax_before_parsing() {
        for op in ["!", "await ", "typeof ", "new ", "keyof "] {
            assert!(prepare(&format!("{}x", op.repeat(600)))
                .unwrap_err()
                .contains("complex"));
        }
    }

    #[test]
    #[ignore = "local latency measurement"]
    fn measure_warm_preflight() {
        use std::time::Instant;
        let source = r#"const win: Win = await cua.window({pid:421});
            const username: Find = {role:"textbox",name:"Login"};
            win.waitFor(username, {timeoutMs:1500});
            win.type("example", username, {replace:true});
            win.click({role:"button",name:"Sign in"});
            return win.snapshot({format:"jpeg",quality:85});"#;
        prepare(source).unwrap();
        let mut ns = Vec::new();
        for _ in 0..2000 {
            let start = Instant::now();
            std::hint::black_box(prepare(std::hint::black_box(source)).unwrap());
            ns.push(start.elapsed().as_nanos());
        }
        ns.sort_unstable();
        eprintln!(
            "{} bytes, n={}, median {} ns, p95 {} ns, p99 {} ns",
            source.len(),
            ns.len(),
            ns[1000],
            ns[1900],
            ns[1980]
        );
    }
}
