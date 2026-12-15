use crate::coordinates::byte_range;
use ropey::Rope;
use std::collections::HashMap;
use std::rc::Rc;
use tower_lsp_server::ls_types::{Documentation, Hover, HoverContents, MarkupContent, MarkupKind};
use veryl_analyzer::attribute::EnumEncodingItem;
use veryl_analyzer::conv::utils::{TypePosition, eval_expr};
use veryl_analyzer::ir::{self, Component, VarKind};
use veryl_analyzer::symbol::{
    ClockDomain, Direction, GenericBoundKind, ModportDefault, Parameter, Port, Symbol, SymbolId,
    SymbolKind as VerylSymbolKind, TbComponentKind, Type as VerylType, TypeKind,
};
use veryl_analyzer::symbol_path::{GenericSymbolPath, SymbolPath, SymbolPathNamespace};
use veryl_analyzer::value::Value;
use veryl_analyzer::{Context, component_manifest_table, resolved_type_table, scope, symbol_table};
use veryl_metadata::ComponentManifest;
use veryl_parser::resource_table::{PathId, TokenId};
use veryl_parser::veryl_grammar_trait::Expression;
use veryl_parser::veryl_token::{Token, TokenSource};
use veryl_parser::veryl_walker::VerylWalker;
use veryl_parser::{
    Finder, InstConnection, InstConnectionKind, Parser, Stringifier, StructMemberTarget,
};

const MAX_HOVER_LIST_ITEMS: usize = 8;
const MAX_EVALUATED_CONSTANT_BITS: usize = 64;

/// Whether `ir_type` represents a single scalar integral/enum value within the display width cap.
fn is_scalar_const_type(ir_type: &ir::Type) -> bool {
    if !ir_type.array.is_empty() {
        return false;
    }
    if !ir_type
        .total_width()
        .is_some_and(|width| width > 0 && width <= MAX_EVALUATED_CONSTANT_BITS)
    {
        return false;
    }
    match &ir_type.kind {
        ir::TypeKind::Clock
        | ir::TypeKind::ClockPosedge
        | ir::TypeKind::ClockNegedge
        | ir::TypeKind::Reset
        | ir::TypeKind::ResetAsyncHigh
        | ir::TypeKind::ResetAsyncLow
        | ir::TypeKind::ResetSyncHigh
        | ir::TypeKind::ResetSyncLow
        | ir::TypeKind::Bit
        | ir::TypeKind::Logic => ir_type.width().dims() <= 1,
        ir::TypeKind::Enum(_) => ir_type.width().is_empty(),
        ir::TypeKind::Struct(_)
        | ir::TypeKind::Union(_)
        | ir::TypeKind::F32
        | ir::TypeKind::F64
        | ir::TypeKind::Module(_)
        | ir::TypeKind::Interface(_)
        | ir::TypeKind::Modport(_, _)
        | ir::TypeKind::Package(_)
        | ir::TypeKind::Instance(_, _)
        | ir::TypeKind::AbstractInterface(_)
        | ir::TypeKind::Type
        | ir::TypeKind::String
        | ir::TypeKind::SystemVerilog
        | ir::TypeKind::Void
        | ir::TypeKind::Unknown => false,
    }
}

/// Extract a scalar constant value when both its type and value fit the scalar display rules.
fn extract_scalar_const_value(ir_type: &ir::Type, val: &Value) -> Option<Value> {
    if is_scalar_const_type(ir_type) && !val.is_xz() && val.width() <= MAX_EVALUATED_CONSTANT_BITS {
        Some(val.clone())
    } else {
        None
    }
}

/// Evaluated IR metadata captured for a declaration token during `analyze_pass2`.
#[derive(Debug, Clone)]
pub(crate) struct EvaluatedDecl {
    pub ir_type: Option<ir::Type>,
    pub value: Option<Value>,
    pub is_let: Option<bool>,
}

/// Per-document snapshot of IR-evaluated declaration types and constant values.
#[derive(Debug, Default)]
pub(crate) struct EvaluatedInfo {
    // The same declaration may have different widths and values at each use.
    // None denotes the declaration itself, evaluated with its defaults.
    declarations: HashMap<(Option<TokenId>, TokenId), EvaluatedDecl>,
}

impl EvaluatedInfo {
    /// Collect evaluated declaration info from `ir` and `resolved_type_table` for `path_id`.
    pub(crate) fn capture(path_id: PathId, ir: &ir::Ir) -> Self {
        let mut info = Self::default();
        // A specialized body can be shared by many instances. Scan its internal
        // variables only once, retaining just the externally visible members.
        let mut members = HashMap::new();
        for component in &ir.components {
            match component {
                Component::Module(module) => {
                    for var in module.variables.values() {
                        info.record_var(None, var);
                    }
                    for declaration in &module.declarations {
                        if let ir::Declaration::Inst(inst) = declaration
                            && let Component::Module(child) = inst.component.as_ref()
                        {
                            let ports_and_params =
                                members.entry(&child.signature).or_insert_with(|| {
                                    child
                                        .variables
                                        .values()
                                        .filter(|var| var.kind.is_port() || var.kind.is_param())
                                        .collect::<Vec<_>>()
                                });
                            for &var in ports_and_params.iter() {
                                info.record_var(Some(inst.token.beg.id), var);
                            }
                        }
                    }
                }
                Component::Interface(interface) => {
                    for var in interface.variables.values() {
                        info.record_var(None, var);
                    }
                }
                Component::SystemVerilog(_) => {}
            }
        }

        // Capture inferred declaration types (e.g. `let x: _ = ...`) in packages,
        // functions, or uninstantiated generic blocks that IR lowering skipped.
        for symbol in symbol_table::get_filtered(|s| s.token.source == path_id) {
            let key = (None, symbol.token.id);
            if info.declarations.contains_key(&key) {
                continue;
            }
            if let Some(ir_type) = resolved_type_table::get(&symbol.token.id) {
                info.declarations.insert(
                    key,
                    EvaluatedDecl {
                        ir_type: Some(ir_type),
                        value: None,
                        is_let: None,
                    },
                );
            }
        }

        info
    }

    fn record_var(&mut self, instance: Option<TokenId>, var: &ir::Variable) {
        // Flattened interface/modport members reuse the port's declaration token
        // with a dotted path; only record the declaration itself.
        if var.path.0.last() != Some(&var.token.beg.text) {
            return;
        }
        let key = (instance, var.token.beg.id);
        let scalar_value =
            if matches!(var.kind, VarKind::Param | VarKind::Const) && var.value.len() == 1 {
                extract_scalar_const_value(&var.r#type, &var.value[0])
            } else {
                None
            };

        let is_let = matches!(var.kind, VarKind::Let);
        if let Some(existing) = self.declarations.get_mut(&key) {
            if existing.ir_type.as_ref() != Some(&var.r#type) {
                existing.ir_type = None;
            }
            if existing.value != scalar_value {
                existing.value = None;
            }
            if existing.is_let != Some(is_let) {
                existing.is_let = None;
            }
            return;
        }

        self.declarations.insert(
            key,
            EvaluatedDecl {
                ir_type: Some(var.r#type.clone()),
                value: scalar_value,
                is_let: Some(is_let),
            },
        );
    }

    pub(crate) fn get(&self, instance: Option<TokenId>, token: TokenId) -> Option<&EvaluatedDecl> {
        self.declarations.get(&(instance, token))
    }
}

pub(crate) fn evaluate_symbol_fallback(symbol: &Symbol) -> Option<EvaluatedDecl> {
    let mut ctx = Context::default();
    ctx.push_namespace(symbol.namespace.clone());

    match &symbol.kind {
        VerylSymbolKind::Parameter(p)
            if !p.is_proto && !matches!(p.r#type.kind, TypeKind::Type | TypeKind::Inferred) =>
        {
            let ir_type = p.r#type.to_ir_type(&mut ctx, TypePosition::Variable).ok();
            let value = p.value.as_ref().and_then(|expr| {
                let (comptime, _) = eval_expr(&mut ctx, ir_type.clone(), expr, false).ok()?;
                if comptime.is_const
                    && let Ok(val) = comptime.get_value()
                {
                    extract_scalar_const_value(&comptime.r#type, val)
                } else {
                    None
                }
            });
            Some(EvaluatedDecl {
                ir_type,
                value,
                is_let: None,
            })
        }
        VerylSymbolKind::TypeDef(td) => {
            let ir_type = td
                .r#type
                .as_ref()
                .and_then(|ty| ty.to_ir_type(&mut ctx, TypePosition::TypeDef).ok());
            ir_type.map(|t| EvaluatedDecl {
                ir_type: Some(t),
                value: None,
                is_let: None,
            })
        }
        VerylSymbolKind::Variable(v) if !matches!(v.r#type.kind, TypeKind::Inferred) => v
            .r#type
            .to_ir_type(&mut ctx, TypePosition::Variable)
            .ok()
            .map(|t| EvaluatedDecl {
                ir_type: Some(t),
                value: None,
                is_let: None,
            }),
        VerylSymbolKind::Port(p)
            if !matches!(p.direction, Direction::Modport | Direction::Interface)
                && !matches!(p.r#type.kind, TypeKind::Inferred) =>
        {
            p.r#type
                .to_ir_type(&mut ctx, TypePosition::Variable)
                .ok()
                .map(|t| EvaluatedDecl {
                    ir_type: Some(t),
                    value: None,
                    is_let: None,
                })
        }
        VerylSymbolKind::StructMember(m) => m
            .r#type
            .to_ir_type(&mut ctx, TypePosition::Variable)
            .ok()
            .map(|t| EvaluatedDecl {
                ir_type: Some(t),
                value: None,
                is_let: None,
            }),
        VerylSymbolKind::UnionMember(m) => m
            .r#type
            .to_ir_type(&mut ctx, TypePosition::Variable)
            .ok()
            .map(|t| EvaluatedDecl {
                ir_type: Some(t),
                value: None,
                is_let: None,
            }),
        _ => None,
    }
}

/// Resolve the primary symbol referenced at a parser cursor location.
pub(crate) fn symbol_at_finder(
    finder: &Finder,
    file_references: Option<&[(SymbolId, Token)]>,
) -> Option<Rc<Symbol>> {
    let token = finder.token?;

    if let Some(conn) = &finder.inst_connection
        && !conn.is_shorthand
        && let Some(sym) = resolve_inst_member(conn, token, file_references)
    {
        return Some(sym);
    }

    if let Some(struct_target) = &finder.struct_member
        && let Some(sym) = resolve_struct_member(struct_target, file_references)
    {
        return Some(sym);
    }

    resolve_normal_symbol(finder, file_references)
}

/// Build an LSP `Hover` for the symbol at `(line, column)` (1-based parser coords).
pub(crate) fn hover_at<'a>(
    current_path: Option<PathId>,
    rope: &Rope,
    parser: &Parser,
    line: usize,
    column: usize,
    file_references: Option<&[(SymbolId, Token)]>,
    evaluated_info: impl Fn(PathId) -> Option<&'a EvaluatedInfo>,
) -> Option<Hover> {
    let mut finder = Finder::new();
    finder.line = line as u32;
    finder.column = column as u32;
    finder.veryl(&parser.veryl);

    let token = finder.token?;
    let range = Some(byte_range(rope, token.pos as usize, token.length as usize));

    let lookup_eval = |symbol: &Symbol| -> Option<EvaluatedDecl> {
        if let TokenSource::File { path, .. } = symbol.token.source
            && let Some(decl) =
                evaluated_info(path).and_then(|info| info.get(None, symbol.token.id))
        {
            return Some(decl.clone());
        }
        evaluate_symbol_fallback(symbol)
    };

    let markdown = if let Some(conn) = &finder.inst_connection {
        let callee = resolve_inst_member(conn, token, file_references);
        // A declaration's default is not the effective value at a connection.
        // If lowering failed, keep the signature without guessing a width.
        let connected = callee.as_ref().and_then(|symbol| {
            evaluated_info(current_path?)?.get(Some(conn.inst_token.id), symbol.token.id)
        });
        let local = if conn.is_shorthand || callee.is_none() {
            resolve_normal_symbol(&finder, file_references)
        } else {
            None
        };
        match (callee, local) {
            (Some(callee_sym), Some(local_sym)) if callee_sym.id != local_sym.id => {
                let role = match conn.kind {
                    InstConnectionKind::Parameter => "Connected Parameter",
                    InstConnectionKind::Port => "Connected Port",
                };
                format_shorthand_hover(
                    role,
                    &callee_sym,
                    connected,
                    &local_sym,
                    lookup_eval(&local_sym).as_ref(),
                )
            }
            (Some(sym), _) => render_symbol_markdown(&sym, connected),
            (None, Some(sym)) => render_symbol_markdown(&sym, lookup_eval(&sym).as_ref()),
            (None, None) => return None,
        }
    } else {
        let symbol = symbol_at_finder(&finder, file_references)?;
        render_symbol_markdown(&symbol, lookup_eval(&symbol).as_ref())
    };

    Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: markdown,
        }),
        range,
    })
}

fn resolve_normal_symbol(
    finder: &Finder,
    file_references: Option<&[(SymbolId, Token)]>,
) -> Option<Rc<Symbol>> {
    let token = finder.token?;

    if let Some((scope, define_context)) = scope::token_scope(token.id) {
        let path = if finder.token_group.is_empty() {
            SymbolPath::new(&[token.text])
        } else {
            SymbolPath::from(finder.token_group.as_slice())
        };
        if let Ok(symbol) =
            symbol_table::resolve(SymbolPathNamespace::from_scope(path, scope, define_context))
        {
            return Some(Rc::clone(&symbol.found));
        }
    }

    // Fallback for generic paths whose name-only `token_group` lacks generic args.
    file_references?
        .iter()
        .find(|(_, reference)| reference.id == token.id)
        .and_then(|(id, _)| symbol_table::get_shared(*id))
}

fn resolve_container_symbol(
    path_tokens: &[Token],
    file_references: Option<&[(SymbolId, Token)]>,
) -> Option<Rc<Symbol>> {
    let last_token = *path_tokens.last()?;

    if let Some((scope, define_context)) = scope::token_scope(last_token.id) {
        let path = SymbolPath::from(path_tokens);
        if let Ok(resolved) =
            symbol_table::resolve(SymbolPathNamespace::from_scope(path, scope, define_context))
        {
            return Some(Rc::clone(&resolved.found));
        }
    }

    file_references?
        .iter()
        .find(|(_, reference)| reference.id == last_token.id)
        .and_then(|(id, _)| symbol_table::get_shared(*id))
}

fn resolve_component_from_inst(
    conn: &InstConnection,
    file_references: Option<&[(SymbolId, Token)]>,
) -> Option<Rc<Symbol>> {
    let mut current =
        resolve_container_symbol(&conn.component_path, file_references).or_else(|| {
            let (scope, define_context) = scope::token_scope(conn.inst_token.id)?;
            let inst_path = SymbolPath::new(&[conn.inst_token.text]);
            symbol_table::resolve(SymbolPathNamespace::from_scope(
                inst_path,
                scope,
                define_context,
            ))
            .ok()
            .map(|r| Rc::clone(&r.found))
        })?;

    for _ in 0..8 {
        match &current.kind {
            VerylSymbolKind::Module(_) | VerylSymbolKind::Interface(_) => return Some(current),
            VerylSymbolKind::GenericInstance(gi) => {
                current = symbol_table::get_rc(gi.base)?;
            }
            VerylSymbolKind::AliasModule(am) => {
                current = Rc::clone(
                    &symbol_table::resolve((&am.target.generic_path(), &current.namespace))
                        .ok()?
                        .found,
                );
            }
            VerylSymbolKind::AliasInterface(ai) => {
                current = Rc::clone(
                    &symbol_table::resolve((&ai.target.generic_path(), &current.namespace))
                        .ok()?
                        .found,
                );
            }
            VerylSymbolKind::GenericParameter(gp) => match &gp.bound {
                GenericBoundKind::Inst(path) => {
                    current = Rc::clone(
                        &symbol_table::resolve((&path.generic_path(), &current.namespace))
                            .ok()?
                            .found,
                    );
                }
                GenericBoundKind::Proto(ty) => {
                    let (_, resolved_sym) = ty.trace_user_defined(Some(&current.namespace))?;
                    current = Rc::new(resolved_sym?);
                }
                GenericBoundKind::Type => return None,
            },
            VerylSymbolKind::Instance(inst) => {
                current = Rc::clone(
                    &symbol_table::resolve((&inst.type_name.generic_path(), &current.namespace))
                        .ok()?
                        .found,
                );
            }
            _ => return None,
        }
    }
    None
}

fn resolve_inst_member(
    conn: &InstConnection,
    member_token: Token,
    file_references: Option<&[(SymbolId, Token)]>,
) -> Option<Rc<Symbol>> {
    let component = resolve_component_from_inst(conn, file_references)?;
    match (&component.kind, conn.kind) {
        (VerylSymbolKind::Module(m), InstConnectionKind::Parameter) => m
            .parameters
            .iter()
            .find(|p| p.name == member_token.text)
            .and_then(|p| symbol_table::get_rc(p.symbol)),
        (VerylSymbolKind::Module(m), InstConnectionKind::Port) => m
            .ports
            .iter()
            .find(|p| p.name() == member_token.text)
            .and_then(|p| symbol_table::get_rc(p.symbol)),
        (VerylSymbolKind::Interface(i), InstConnectionKind::Parameter) => i
            .parameters
            .iter()
            .find(|p| p.name == member_token.text)
            .and_then(|p| symbol_table::get_rc(p.symbol)),
        _ => None,
    }
}

fn resolve_struct_member(
    target: &StructMemberTarget,
    file_references: Option<&[(SymbolId, Token)]>,
) -> Option<Rc<Symbol>> {
    let mut current = resolve_container_symbol(&target.type_path, file_references)?;
    for _ in 0..8 {
        match &current.kind {
            VerylSymbolKind::Struct(s) => {
                return s
                    .members
                    .iter()
                    .filter_map(|id| symbol_table::get_rc(*id))
                    .find(|m| m.token.text == target.member.text);
            }
            VerylSymbolKind::Union(u) => {
                return u
                    .members
                    .iter()
                    .filter_map(|id| symbol_table::get_rc(*id))
                    .find(|m| m.token.text == target.member.text);
            }
            VerylSymbolKind::GenericInstance(gi) => {
                current = symbol_table::get_rc(gi.base)?;
            }
            VerylSymbolKind::TypeDef(td) => {
                let ty = td.r#type.as_ref()?;
                let (_, resolved_sym) = ty.trace_user_defined(Some(&current.namespace))?;
                current = Rc::new(resolved_sym?);
            }
            _ => return None,
        }
    }
    None
}

fn format_shorthand_hover(
    callee_role: &str,
    callee: &Symbol,
    callee_eval: Option<&EvaluatedDecl>,
    local: &Symbol,
    local_eval: Option<&EvaluatedDecl>,
) -> String {
    format!(
        "**{callee_role}**\n\n{}\n\n---\n\n**Local Argument**\n\n{}",
        render_symbol_markdown(callee, callee_eval),
        render_symbol_markdown(local, local_eval)
    )
}

pub(crate) fn render_symbol_markdown(symbol: &Symbol, eval: Option<&EvaluatedDecl>) -> String {
    if let VerylSymbolKind::TbComponent(tb) = &symbol.kind
        && let TbComponentKind::External(key) = tb.kind
        && let Some(manifest) = component_manifest_table::get(key)
    {
        return format!(
            "```veryl\n{}\n```\n\n{}",
            format_symbol_signature(symbol, eval),
            manifest_markdown(&manifest)
        );
    }

    let mut sections = Vec::new();
    let signature = format_symbol_signature(symbol, eval);
    sections.push(format!("```veryl\n{signature}\n```"));

    let details = collect_symbol_details(symbol, eval);
    if !details.is_empty() {
        sections.push(details.join(" · "));
    }

    if !symbol.doc_comment.is_empty() {
        let doc = symbol.doc_comment.format(false);
        let trimmed = doc.trim();
        if !trimmed.is_empty() {
            sections.push(trimmed.to_string());
        }
    } else if let VerylSymbolKind::Instance(inst) = &symbol.kind
        && let Ok(target) =
            symbol_table::resolve((&inst.type_name.generic_path(), &symbol.namespace))
        && !target.found.doc_comment.is_empty()
    {
        let doc = target.found.doc_comment.format(false);
        let trimmed = doc.trim();
        if !trimmed.is_empty() {
            sections.push(trimmed.to_string());
        }
    }

    if sections.len() > 2 {
        format!(
            "{}\n\n{}\n\n---\n\n{}",
            sections[0],
            sections[1],
            sections[2..].join("\n\n")
        )
    } else {
        sections.join("\n\n")
    }
}

fn collect_symbol_details(symbol: &Symbol, eval: Option<&EvaluatedDecl>) -> Vec<String> {
    let mut details = Vec::new();

    if !symbol.namespace.paths.is_empty() {
        details.push(format!("in `{}`", symbol.namespace));
    }

    let ir_type = eval.and_then(|e| e.ir_type.as_ref());
    match &symbol.kind {
        VerylSymbolKind::Parameter(p) => {
            if let Some(ir_t) = ir_type {
                if let Some(width) = format_width_detail(ir_t) {
                    details.push(width_markdown(&width));
                }
                if !matches!(p.r#type.kind, TypeKind::Type) && p.r#type.kind.is_UserDefined() {
                    details.push(format!("Type: `{ir_t}`"));
                }
            }
            if let Some(val) = eval
                .and_then(|e| e.value.as_ref())
                .and_then(format_ir_value)
            {
                details.push(format!("Value: `{val}`"));
            }
        }
        VerylSymbolKind::EnumMember(em) => {
            if let Some(val) = em.value.value() {
                details.push(format!("Value: `{}`", format_biguint_value(val)));
            }
        }
        VerylSymbolKind::Enum(e) => {
            if e.width > 0 {
                details.push(width_markdown(&format_bits_label(e.width)));
            }
            match e.encoding {
                EnumEncodingItem::Sequential => {}
                EnumEncodingItem::Onehot => details.push("Encoding: `onehot`".to_string()),
                EnumEncodingItem::Gray => details.push("Encoding: `gray`".to_string()),
            }
        }
        VerylSymbolKind::Variable(v) => {
            if let Some(ir_t) = ir_type {
                if let Some(width) = format_width_detail(ir_t) {
                    details.push(width_markdown(&width));
                }
                if !matches!(v.r#type.kind, TypeKind::Inferred) && v.r#type.kind.is_UserDefined() {
                    details.push(format!("Evaluated: `{ir_t}`"));
                }
            }
            if let Some(cd) = format_clock_domain(&v.clock_domain) {
                details.push(format!("Clock domain: `{cd}`"));
            }
        }
        VerylSymbolKind::Port(p) => {
            if let Some(ir_t) = ir_type
                && let Some(width) = format_width_detail(ir_t)
            {
                details.push(width_markdown(&width));
            }
            if let Some(cd) = format_clock_domain(&p.clock_domain) {
                details.push(format!("Clock domain: `{cd}`"));
            }
        }
        VerylSymbolKind::ModportVariableMember(m) => {
            if let Some(var_sym) = symbol_table::get_rc(m.variable)
                && let VerylSymbolKind::Variable(v) = &var_sym.kind
            {
                details.push(format!("Type: `{}`", format_veryl_type(&v.r#type)));
            }
        }
        VerylSymbolKind::TypeDef(td) => {
            if let Some(ty) = &td.r#type
                && let Some((resolved_ty, resolved_sym)) =
                    ty.trace_user_defined(Some(&symbol.namespace))
            {
                let original = format_veryl_type(ty);
                let resolved_str = format_veryl_type(&resolved_ty);
                if resolved_str != original {
                    details.push(format!("Resolves to: `{resolved_str}`"));
                } else if let Some(sym) = resolved_sym {
                    let kind_label = match sym.kind {
                        VerylSymbolKind::Struct(_) => Some("struct"),
                        VerylSymbolKind::Union(_) => Some("union"),
                        VerylSymbolKind::Enum(_) => Some("enum"),
                        _ => None,
                    };
                    if let Some(label) = kind_label {
                        details.push(format!("Target: {label} `{}`", sym.token.text));
                    }
                }
            }
        }
        _ => {
            if let Some(ir_t) = ir_type
                && let Some(width) = format_width_detail(ir_t)
            {
                details.push(width_markdown(&width));
            }
        }
    }

    details
}

trait TypeKindExt {
    #[allow(non_snake_case)]
    fn is_UserDefined(&self) -> bool;
}

impl TypeKindExt for TypeKind {
    fn is_UserDefined(&self) -> bool {
        matches!(self, TypeKind::UserDefined(_))
    }
}

fn format_symbol_signature(symbol: &Symbol, eval: Option<&EvaluatedDecl>) -> String {
    let name = symbol.token.text.to_string();
    let vis = if symbol.public { "pub " } else { "" };

    match &symbol.kind {
        VerylSymbolKind::Port(p) => {
            let proto = if p.is_proto { "proto " } else { "" };
            let cd = inline_clock_domain(&p.clock_domain);
            let default_suffix = p
                .default_value
                .as_ref()
                .map(|expr| format!(" = {}", stringify_expr(expr)))
                .unwrap_or_default();
            if matches!(p.direction, Direction::Interface) {
                format!(
                    "{proto}{name}: {cd}{}{default_suffix}",
                    format_veryl_type(&p.r#type)
                )
            } else {
                format!(
                    "{proto}{name}: {} {cd}{}{default_suffix}",
                    p.direction,
                    format_veryl_type(&p.r#type)
                )
            }
        }
        VerylSymbolKind::Variable(v) => {
            let kw = match eval.and_then(|e| e.is_let) {
                Some(true) => "let",
                _ => "var",
            };
            let cd = inline_clock_domain(&v.clock_domain);
            if matches!(v.r#type.kind, TypeKind::Inferred) {
                if let Some(ir_t) = eval.and_then(|e| e.ir_type.as_ref()) {
                    format!("{kw} {name}: {cd}{ir_t}")
                } else {
                    format!("{kw} {name}: _")
                }
            } else {
                format!("{kw} {name}: {cd}{}", format_veryl_type(&v.r#type))
            }
        }
        VerylSymbolKind::Parameter(p) => {
            let proto = if p.is_proto { "proto " } else { "" };
            let kw = if p.kind.is_const() { "const" } else { "param" };
            let val_suffix = p
                .value
                .as_ref()
                .map(|expr| format!(" = {}", stringify_expr(expr)))
                .unwrap_or_default();
            format!(
                "{proto}{kw} {name}: {}{val_suffix}",
                format_veryl_type(&p.r#type)
            )
        }
        VerylSymbolKind::Module(m) => {
            let proto = if m.is_proto { "proto " } else { "" };
            let generics = format_generic_params(&m.generic_parameters);
            let params = format_param_list(&m.parameters);
            let ports = format_port_list(&m.ports);
            format!("{vis}{proto}module {name}{generics}{params}{ports}")
        }
        VerylSymbolKind::AliasModule(am) => {
            let proto = if am.is_proto { "proto " } else { "" };
            format!(
                "{vis}{proto}alias module {name} = {}",
                format_generic_symbol_path(&am.target)
            )
        }
        VerylSymbolKind::Interface(i) => {
            let proto = if i.is_proto { "proto " } else { "" };
            let generics = format_generic_params(&i.generic_parameters);
            let params = format_param_list(&i.parameters);
            format!("{vis}{proto}interface {name}{generics}{params}")
        }
        VerylSymbolKind::AliasInterface(ai) => {
            let proto = if ai.is_proto { "proto " } else { "" };
            format!(
                "{vis}{proto}alias interface {name} = {}",
                format_generic_symbol_path(&ai.target)
            )
        }
        VerylSymbolKind::Package(p) => {
            let proto = if p.is_proto { "proto " } else { "" };
            let generics = format_generic_params(&p.generic_parameters);
            format!("{vis}{proto}package {name}{generics}")
        }
        VerylSymbolKind::AliasPackage(ap) => {
            let proto = if ap.is_proto { "proto " } else { "" };
            format!(
                "{vis}{proto}alias package {name} = {}",
                format_generic_symbol_path(&ap.target)
            )
        }
        VerylSymbolKind::Function(f) => {
            let proto = if f.is_proto { "proto " } else { "" };
            let generics = format_generic_params(&f.generic_parameters);
            let ports = format_port_list(&f.ports);
            let ports = if ports.is_empty() {
                "()".to_string()
            } else {
                ports
            };
            let ret = f
                .ret
                .as_ref()
                .map(|r| format!(" -> {}", format_veryl_type(r)))
                .unwrap_or_default();
            format!("{vis}{proto}function {name}{generics}{ports}{ret}")
        }
        VerylSymbolKind::Struct(s) => {
            let generics = format_generic_params(&s.generic_parameters);
            let body = format_member_list(&s.members, format_struct_or_union_member);
            format!("{vis}struct {name}{generics} {body}")
        }
        VerylSymbolKind::StructMember(sm) => {
            format!("{name}: {}", format_veryl_type(&sm.r#type))
        }
        VerylSymbolKind::Union(u) => {
            let generics = format_generic_params(&u.generic_parameters);
            let body = format_member_list(&u.members, format_struct_or_union_member);
            format!("{vis}union {name}{generics} {body}")
        }
        VerylSymbolKind::UnionMember(um) => {
            format!("{name}: {}", format_veryl_type(&um.r#type))
        }
        VerylSymbolKind::TypeDef(td) => {
            let proto = if td.is_proto { "proto " } else { "" };
            if let Some(ty) = &td.r#type {
                format!("{vis}{proto}type {name} = {}", format_veryl_type(ty))
            } else {
                format!("{vis}{proto}type {name}")
            }
        }
        VerylSymbolKind::Enum(e) => {
            let base = e
                .r#type
                .as_ref()
                .map(|t| format!(": {}", format_veryl_type(t)))
                .unwrap_or_default();
            let body = format_member_list(&e.members, |sym| sym.token.text.to_string());
            format!("{vis}enum {name}{base} {body}")
        }
        VerylSymbolKind::EnumMember(em) => {
            if let veryl_analyzer::symbol::EnumMemberValue::ExplicitValue(expr, _) = &em.value {
                format!("{name} = {}", stringify_expr(expr))
            } else {
                name
            }
        }
        VerylSymbolKind::EnumMemberMangled => name,
        VerylSymbolKind::Modport(mp) => {
            let body = format_member_list(&mp.members, format_modport_member);
            let default_note = mp
                .default
                .as_ref()
                .map(|d| match d {
                    ModportDefault::Input => "..input",
                    ModportDefault::Output => "..output",
                    ModportDefault::Same(_) => "..same",
                    ModportDefault::Converse(_) => "..converse",
                })
                .map(|d| format!(" /* {d} */"))
                .unwrap_or_default();
            format!("modport {name} {body}{default_note}")
        }
        VerylSymbolKind::ModportVariableMember(m) => {
            let ty_suffix = symbol_table::get_rc(m.variable)
                .and_then(|s| match &s.kind {
                    VerylSymbolKind::Variable(v) => {
                        Some(format!(" /* {} */", format_veryl_type(&v.r#type)))
                    }
                    _ => None,
                })
                .unwrap_or_default();
            format!("{name}: {}{ty_suffix}", m.direction)
        }
        VerylSymbolKind::ModportFunctionMember(m) => {
            if let Some(func_sym) = symbol_table::get_rc(m.function)
                && matches!(func_sym.kind, VerylSymbolKind::Function(_))
            {
                return format_symbol_signature(&func_sym, None);
            }
            format!("{name}: import")
        }
        VerylSymbolKind::Instance(inst) => {
            let cd = inline_clock_domain(&inst.clock_domain);
            let array = if inst.array.is_empty() {
                String::new()
            } else {
                let dims: Vec<_> = inst.array.iter().map(stringify_expr).collect();
                format!(" [{}]", dims.join(", "))
            };
            format!(
                "inst {name}: {cd}{}{array}",
                format_generic_symbol_path(&inst.type_name)
            )
        }
        VerylSymbolKind::GenericParameter(gp) => {
            let default_suffix = gp
                .default_value
                .as_ref()
                .map(|d| format!(" = {}", format_generic_symbol_path(d)))
                .unwrap_or_default();
            format!(
                "{name}: {}{default_suffix}",
                format_generic_bound(&gp.bound)
            )
        }
        VerylSymbolKind::GenericConst(gc) => {
            format!(
                "const {name}: {} = {}",
                format_generic_bound(&gc.bound),
                stringify_expr(&gc.value)
            )
        }
        VerylSymbolKind::GenericInstance(gi) => {
            let base = symbol_table::get_rc(gi.base)
                .map(|b| b.token.text.to_string())
                .unwrap_or_else(|| name.clone());
            let args: Vec<_> = gi
                .arguments
                .iter()
                .map(format_generic_symbol_path)
                .collect();
            format!("{base}::<{}>", args.join(", "))
        }
        VerylSymbolKind::Genvar => format!("for {name}: genvar"),
        VerylSymbolKind::ClockDomain => format!("clock domain {name}"),
        VerylSymbolKind::Test(_) => format!("#[test] {name}"),
        VerylSymbolKind::TbComponent(tb) => format!("$tb::{name} ({})", tb.kind),
        VerylSymbolKind::ProjectProperty(pp) => {
            format!(
                "$prop::{name}: {} = {}",
                pp.value.type_name(),
                pp.value.value_string()
            )
        }
        VerylSymbolKind::SystemVerilog => format!("systemverilog {name}"),
        VerylSymbolKind::SystemFunction(_) => format!("{name}(...)"),
        VerylSymbolKind::Namespace => format!("namespace {name}"),
        VerylSymbolKind::PropNamespace => "$prop".to_string(),
        VerylSymbolKind::Block => format!("block {name}"),
        VerylSymbolKind::Embed => format!("embed {name}"),
    }
}

fn format_struct_or_union_member(sym: &Symbol) -> String {
    match &sym.kind {
        VerylSymbolKind::StructMember(m) => {
            format!("{}: {}", sym.token.text, format_veryl_type(&m.r#type))
        }
        VerylSymbolKind::UnionMember(m) => {
            format!("{}: {}", sym.token.text, format_veryl_type(&m.r#type))
        }
        _ => sym.token.text.to_string(),
    }
}

fn format_modport_member(sym: &Symbol) -> String {
    match &sym.kind {
        VerylSymbolKind::ModportVariableMember(m) => {
            format!("{}: {}", sym.token.text, m.direction)
        }
        VerylSymbolKind::ModportFunctionMember(_) => format!("{}: import", sym.token.text),
        _ => sym.token.text.to_string(),
    }
}

fn format_generic_params(ids: &[SymbolId]) -> String {
    if ids.is_empty() {
        return String::new();
    }
    let items: Vec<_> = ids
        .iter()
        .filter_map(|id| symbol_table::get_rc(*id))
        .map(|sym| match &sym.kind {
            VerylSymbolKind::GenericParameter(gp) => {
                format!("{}: {}", sym.token.text, format_generic_bound(&gp.bound))
            }
            _ => sym.token.text.to_string(),
        })
        .collect();
    if items.is_empty() {
        String::new()
    } else {
        format!("::<{}>", items.join(", "))
    }
}

fn format_param_list(params: &[Parameter]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let items: Vec<_> = params
        .iter()
        .take(MAX_HOVER_LIST_ITEMS)
        .map(|p| {
            let prop = p.property();
            let kw = if prop.kind.is_const() {
                "const"
            } else {
                "param"
            };
            let val = prop
                .value
                .as_ref()
                .map(|expr| format!(" = {}", stringify_expr(expr)))
                .unwrap_or_default();
            format!("{kw} {}: {}{val}", p.name, format_veryl_type(&prop.r#type))
        })
        .collect();
    format_delimited_group(" #(", ")", items, params.len())
}

fn format_port_list(ports: &[Port]) -> String {
    if ports.is_empty() {
        return String::new();
    }
    let items: Vec<_> = ports
        .iter()
        .take(MAX_HOVER_LIST_ITEMS)
        .map(|p| {
            let prop = p.property();
            let cd = inline_clock_domain(&prop.clock_domain);
            if matches!(prop.direction, Direction::Interface) {
                format!("{}: {cd}{}", p.name(), format_veryl_type(&prop.r#type))
            } else {
                format!(
                    "{}: {} {cd}{}",
                    p.name(),
                    prop.direction,
                    format_veryl_type(&prop.r#type)
                )
            }
        })
        .collect();
    format_delimited_group(" (", ")", items, ports.len())
}

fn format_member_list(ids: &[SymbolId], fmt_member: fn(&Symbol) -> String) -> String {
    if ids.is_empty() {
        return "{}".to_string();
    }
    let items: Vec<_> = ids
        .iter()
        .take(MAX_HOVER_LIST_ITEMS)
        .filter_map(|id| symbol_table::get_rc(*id))
        .map(|sym| fmt_member(&sym))
        .collect();
    format_delimited_group("{", "}", items, ids.len())
}

fn format_delimited_group(
    open: &str,
    close: &str,
    mut items: Vec<String>,
    total_len: usize,
) -> String {
    if total_len > MAX_HOVER_LIST_ITEMS {
        items.push(format!(
            "... /* +{} more */",
            total_len - MAX_HOVER_LIST_ITEMS
        ));
    }
    if items.len() <= 2 && total_len <= 2 {
        let space = if open == "{" { " " } else { "" };
        format!("{open}{space}{}{space}{close}", items.join(", "))
    } else {
        let body = items
            .into_iter()
            .map(|item| format!("    {item},"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{open}\n{body}\n{close}")
    }
}

pub(crate) fn stringify_expr(expr: &Expression) -> String {
    let mut stringifier = Stringifier::new();
    stringifier.expression(expr);
    stringifier.as_str().trim().to_string()
}

fn format_generic_symbol_path(path: &GenericSymbolPath) -> String {
    path.paths
        .iter()
        .map(|seg| {
            let base = seg.base.text.to_string();
            if seg.arguments.is_empty() {
                base
            } else {
                let args: Vec<_> = seg
                    .arguments
                    .iter()
                    .map(format_generic_symbol_path)
                    .collect();
                format!("{base}::<{}>", args.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("::")
}

fn format_generic_bound(bound: &GenericBoundKind) -> String {
    match bound {
        GenericBoundKind::Type => "type".to_string(),
        GenericBoundKind::Inst(path) => format_generic_symbol_path(path),
        GenericBoundKind::Proto(ty) => format_veryl_type(ty),
    }
}

pub(crate) fn format_veryl_type(ty: &VerylType) -> String {
    let mut text = String::new();
    for m in &ty.modifier {
        text.push_str(&m.to_string());
        text.push(' ');
    }
    match &ty.kind {
        TypeKind::UserDefined(ud) => text.push_str(&format_generic_symbol_path(&ud.path)),
        other => text.push_str(&other.to_string()),
    }
    if !ty.width.is_empty() {
        let dims: Vec<_> = ty.width.iter().map(stringify_expr).collect();
        text.push('<');
        text.push_str(&dims.join(", "));
        text.push('>');
    }
    if !ty.array.is_empty() {
        let dims: Vec<_> = ty.array.iter().map(stringify_expr).collect();
        text.push_str(" [");
        text.push_str(&dims.join(", "));
        text.push(']');
    }
    text
}

fn inline_clock_domain(cd: &ClockDomain) -> String {
    match cd {
        ClockDomain::Explicit(id) => symbol_table::get_rc(*id)
            .map(|s| format!("'{} ", s.token.text))
            .unwrap_or_default(),
        _ => String::new(),
    }
}

pub(crate) fn format_clock_domain(cd: &ClockDomain) -> Option<String> {
    match cd {
        ClockDomain::Explicit(id) => {
            symbol_table::get_rc(*id).map(|s| format!("'{}", s.token.text))
        }
        ClockDomain::Inferred(id) => {
            symbol_table::get_rc(*id).map(|s| format!("'{} (inferred)", s.token.text))
        }
        ClockDomain::Implicit | ClockDomain::Inferable | ClockDomain::None => None,
    }
}

pub(crate) fn width_markdown(detail: &str) -> String {
    format!("Width: `{detail}`")
}

fn format_bits_label(n: usize) -> String {
    if n == 1 {
        "1 bit".to_string()
    } else {
        format!("{n} bits")
    }
}

pub(crate) fn format_width_detail(ir_type: &ir::Type) -> Option<String> {
    if !ir_type.kind.is_bit_sized() {
        return None;
    }
    let width = ir_type.total_width()?;
    if ir_type.is_array() {
        if let Some(total) = ir_type.total_bits() {
            Some(format!(
                "{} per element ({} total)",
                format_bits_label(width),
                format_bits_label(total)
            ))
        } else {
            Some(format!("{} per element", format_bits_label(width)))
        }
    } else {
        Some(format_bits_label(width))
    }
}

pub(crate) fn format_ir_value(val: &Value) -> Option<String> {
    if val.is_xz() || val.width() > MAX_EVALUATED_CONSTANT_BITS {
        return None;
    }
    let dec = val.format_dec();
    if val.to_u64().is_some_and(|n| n < 10) {
        return Some(dec);
    }
    let hex_raw = val.format_hex();
    let hex = hex_raw.trim_start_matches('0');
    let hex = if hex.is_empty() { "0" } else { hex };
    Some(format!("{dec} (0x{hex})"))
}

fn format_biguint_value<T: std::fmt::Display + std::fmt::LowerHex>(val: &T) -> String {
    let dec = val.to_string();
    if dec.len() > 1 {
        format!("{dec} (0x{val:x})")
    } else {
        dec
    }
}

pub(crate) fn component_documentation(symbol: &Symbol) -> Option<Documentation> {
    let VerylSymbolKind::TbComponent(x) = &symbol.kind else {
        return None;
    };
    let TbComponentKind::External(key) = x.kind else {
        return None;
    };
    let manifest = component_manifest_table::get(key)?;
    Some(Documentation::MarkupContent(MarkupContent {
        kind: MarkupKind::Markdown,
        value: manifest_markdown(&manifest),
    }))
}

pub(crate) fn manifest_markdown(manifest: &ComponentManifest) -> String {
    fn doc_suffix(doc: &Option<String>) -> String {
        doc.as_ref().map(|x| format!(" — {x}")).unwrap_or_default()
    }

    let mut ret = String::new();
    if let Some(doc) = &manifest.doc {
        ret.push_str(doc);
        ret.push('\n');
    }
    if let Some(kind) = &manifest.kind {
        ret.push_str(&format!("{kind} component\n"));
    } else {
        ret.push_str("component kind is not declared; both `inst` and `var` forms may apply\n");
    }
    if !manifest.ports.is_empty() {
        ret.push_str("\n**Ports**\n");
        for port in &manifest.ports {
            // A role names the Veryl type directly (always 1 bit); data-port
            // widths are inferred from the connection.
            let ty = match port.role.as_deref() {
                Some(role) => role.to_string(),
                None => port.dir.clone(),
            };
            ret.push_str(&format!(
                "- `{}`: {}{}\n",
                port.name,
                ty,
                doc_suffix(&port.doc)
            ));
        }
    }
    for group in &manifest.groups {
        ret.push_str(&format!(
            "\n**Interface `{}`** ({}.{})\n",
            group.name, group.interface, group.modport
        ));
        for m in &group.members {
            ret.push_str(&format!(
                "- `{}`: {}{}\n",
                m.member,
                m.dir,
                doc_suffix(&m.doc)
            ));
        }
    }
    if !manifest.params.is_empty() {
        ret.push_str("\n**Params**\n");
        for param in &manifest.params {
            let optional = if param.optional { " (optional)" } else { "" };
            ret.push_str(&format!(
                "- `{}`: {}{}{}\n",
                param.name,
                param.ty,
                optional,
                doc_suffix(&param.doc)
            ));
        }
    }
    if !manifest.methods.is_empty() {
        ret.push_str("\n**Methods**\n");
        for method in &manifest.methods {
            let args: Vec<_> = method
                .args
                .iter()
                .map(|arg| format!("{}: {}", arg.name, arg.ty))
                .collect();
            let ret_ty = method.ret_suffix();
            ret.push_str(&format!(
                "- `{}({}){}`{}\n",
                method.name,
                args.join(", "),
                ret_ty,
                doc_suffix(&method.doc)
            ));
        }
    }
    ret
}

#[cfg(test)]
mod tests {
    use super::*;
    use veryl_analyzer::{Analyzer, Context};
    use veryl_metadata::Metadata;
    use veryl_parser::resource_table;

    fn utf16_pos(code: &str, needle: &str, occurrence: usize) -> (usize, usize) {
        let mut search_from = 0;
        let mut offset = None;
        for _ in 0..=occurrence {
            let rel = code[search_from..].find(needle).unwrap();
            let pos = search_from + rel;
            offset = Some(pos);
            search_from = pos + needle.len();
        }
        let offset = offset.unwrap();
        let line = code[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
        let line_start = code[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let column = code[line_start..offset].chars().count() + 1;
        (line, column)
    }

    #[test]
    fn multi_instantiation_conflicting_params_suppress_single_evaluated_value() {
        let code = r#"
module Sub::<W: u32> (
    d: input logic<W>,
    q: output logic<W>,
) {
    const DOUBLE: u32 = W * 2;
    let _k: u32 = DOUBLE;
    assign q = d;
}
module Top (a: input logic<8>, b: input logic<16>, y0: output logic<8>, y1: output logic<16>) {
    inst u0: Sub::<8> (d: a, q: y0);
    inst u1: Sub::<16> (d: b, q: y1);
}
"#;
        let path = std::path::PathBuf::from("multi_inst_hover.veryl");
        let metadata = Metadata::create_default("multi_inst_hover").unwrap();
        let parser = Parser::parse(code, &path).unwrap();
        let analyzer = Analyzer::new(&metadata);
        let mut context = Context::default();
        let mut ir = ir::Ir::default();
        let mut errors = analyzer.analyze_pass1("multi_inst_hover", &parser.veryl);
        errors.append(&mut Analyzer::analyze_post_pass1());
        errors.append(&mut analyzer.analyze_pass2(&parser.veryl, &mut context, Some(&mut ir)));
        errors.append(&mut Analyzer::analyze_post_pass2(&ir));
        assert!(errors.is_empty(), "{errors:?}");

        let path_id = resource_table::get_path_id(path).unwrap();
        let info = EvaluatedInfo::capture(path_id, &ir);
        let evaluated = |id| (id == path_id).then_some(&info);
        let rope = Rope::from_str(code);

        let (line, col) = utf16_pos(code, "DOUBLE: u32", 0);
        let hover = hover_at(Some(path_id), &rope, &parser, line, col, None, evaluated).unwrap();
        let HoverContents::Markup(MarkupContent { kind, value }) = hover.contents else {
            panic!("expected markdown hover");
        };
        assert_eq!(kind, MarkupKind::Markdown);
        assert!(
            value.contains("```veryl\nconst DOUBLE: u32 = W*2\n```"),
            "{value}"
        );
        assert!(!value.contains("Value: `16"), "{value}");
        assert!(!value.contains("Value: `32"), "{value}");

        let (d_line, d_col) = utf16_pos(code, "d: input logic<W>", 0);
        let d_hover = hover_at(
            Some(path_id),
            &rope,
            &parser,
            d_line,
            d_col,
            None,
            evaluated,
        )
        .unwrap();
        let HoverContents::Markup(MarkupContent { value: d_val, .. }) = d_hover.contents else {
            panic!("expected markdown hover");
        };
        assert!(d_val.contains("d: input logic<W>"), "{d_val}");
        assert!(!d_val.contains("Width: `8 bits`"), "{d_val}");
        assert!(!d_val.contains("Width: `16 bits`"), "{d_val}");
    }

    #[test]
    fn external_tb_component_renders_manifest_markdown() {
        use veryl_analyzer::namespace::Namespace;
        use veryl_analyzer::symbol::{DocComment, TbComponentProperty};
        use veryl_metadata::component_manifest::{ManifestMethod, ManifestParam, ManifestPort};

        let key = resource_table::insert_str("tb_hover_model");
        component_manifest_table::insert(
            key,
            ComponentManifest {
                kind: Some("clocked".to_string()),
                doc: Some("External checker component.".to_string()),
                ports: vec![ManifestPort {
                    name: "clk".to_string(),
                    dir: "input".to_string(),
                    role: Some("clock".to_string()),
                    doc: Some("Sampling clock.".to_string()),
                }],
                groups: vec![],
                params: vec![],
                requires: vec![],
                methods: vec![ManifestMethod {
                    name: "step".to_string(),
                    args: vec![ManifestParam {
                        name: "cycles".to_string(),
                        ty: "u32".to_string(),
                        optional: false,
                        doc: None,
                    }],
                    ret: None,
                    ret_width: None,
                    doc: Some("Advance simulation.".to_string()),
                }],
            },
        );
        let token = Token::builtin_text("hover_model");
        let symbol = Symbol::new(
            &token,
            VerylSymbolKind::TbComponent(TbComponentProperty {
                kind: TbComponentKind::External(key),
                generic_parameters: vec![],
            }),
            &Namespace::new(),
            true,
            DocComment::default(),
        );

        let rendered = render_symbol_markdown(&symbol, None);
        assert!(
            rendered.contains("```veryl\n$tb::hover_model"),
            "{rendered}"
        );
        assert!(
            rendered.contains("External checker component."),
            "{rendered}"
        );
        assert!(rendered.contains("**Ports**"), "{rendered}");
        assert!(
            rendered.contains("- `clk`: clock — Sampling clock."),
            "{rendered}"
        );
        assert!(
            rendered.contains("- `step(cycles: u32)` — Advance simulation."),
            "{rendered}"
        );
    }

    #[test]
    fn wide_and_non_scalar_packed_constants_omit_evaluated_value() {
        let code = r#"
module Top {
    struct Pair {
        a: bit<8>,
        b: bit<8>,
    }
    enum Color: logic<2> {
        Red = 0,
        Green = 1,
    }
    const SCALAR64: bit<64> = 64'h1234;
    const WIDE65: bit<65> = 65'h1_0000_0000_0000_0000;
    const PACKED2D: bit<2, 4> = '0;
    const STRUCT_CONST: Pair = Pair'{a: 1, b: 2};
    const ENUM_SCALAR: Color = Color::Green;
    const ENUM_PACKED: Color<2> = {Color::Green, Color::Red};
}
"#;
        let path = std::path::PathBuf::from("wide_non_scalar_hover.veryl");
        let metadata = Metadata::create_default("wide_non_scalar_hover").unwrap();
        let parser = Parser::parse(code, &path).unwrap();
        let analyzer = Analyzer::new(&metadata);
        let mut context = Context::default();
        let mut ir = ir::Ir::default();
        let mut errors = analyzer.analyze_pass1("wide_non_scalar_hover", &parser.veryl);
        errors.append(&mut Analyzer::analyze_post_pass1());
        errors.append(&mut analyzer.analyze_pass2(&parser.veryl, &mut context, Some(&mut ir)));
        errors.append(&mut Analyzer::analyze_post_pass2(&ir));
        assert!(errors.is_empty(), "{errors:?}");

        let path_id = resource_table::get_path_id(path).unwrap();
        let info = EvaluatedInfo::capture(path_id, &ir);
        let evaluated = |id| (id == path_id).then_some(&info);
        let rope = Rope::from_str(code);

        let hover_md = |needle: &str| -> String {
            let (line, col) = utf16_pos(code, needle, 0);
            let hover =
                hover_at(Some(path_id), &rope, &parser, line, col, None, evaluated).unwrap();
            let HoverContents::Markup(MarkupContent { value, .. }) = hover.contents else {
                panic!("expected markdown hover for {needle}");
            };
            value
        };

        let s64 = hover_md("SCALAR64");
        assert!(s64.contains("Width: `64 bits`"), "{s64}");
        assert!(s64.contains("Value: `4660 (0x1234)`"), "{s64}");

        let w65 = hover_md("WIDE65");
        assert!(w65.contains("Width: `65 bits`"), "{w65}");
        assert!(!w65.contains("Value:"), "{w65}");

        let p2d = hover_md("PACKED2D");
        assert!(p2d.contains("Width: `8 bits`"), "{p2d}");
        assert!(!p2d.contains("Value:"), "{p2d}");

        let st = hover_md("STRUCT_CONST");
        assert!(st.contains("Width: `16 bits`"), "{st}");
        assert!(!st.contains("Value:"), "{st}");

        let es = hover_md("ENUM_SCALAR");
        assert!(es.contains("Width: `2 bits`"), "{es}");
        assert!(es.contains("Value: `1`"), "{es}");

        let ep = hover_md("ENUM_PACKED");
        assert!(ep.contains("Width: `4 bits`"), "{ep}");
        assert!(!ep.contains("Value:"), "{ep}");
    }
}
