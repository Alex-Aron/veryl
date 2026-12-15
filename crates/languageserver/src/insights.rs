use crate::coordinates::byte_range;
use crate::hover::{
    EvaluatedDecl, EvaluatedInfo, evaluate_symbol_fallback, format_clock_domain, format_ir_value,
    format_veryl_type, format_width_detail, width_markdown,
};
use crate::outline::walk_with_handler;
use ropey::Rope;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, CodeLens, Command,
    Diagnostic, DiagnosticSeverity, DiagnosticTag, InlayHint, InlayHintKind, InlayHintLabel,
    InlayHintTooltip, Location, MarkupContent, MarkupKind, NumberOrString, Position, Range,
    SymbolKind, TextEdit,
};
use veryl_analyzer::attribute::Attribute;
use veryl_analyzer::attribute_table;
use veryl_analyzer::namespace::DefineContext;
use veryl_analyzer::resolved_type_table;
use veryl_analyzer::scope;
use veryl_analyzer::symbol::{ClockDomain, Symbol, SymbolId, SymbolKind as VerylSymbolKind};
use veryl_analyzer::symbol_path::{GenericSymbolPath, GenericSymbolPathNamespace};
use veryl_analyzer::symbol_table;
use veryl_analyzer::{ir, ir::Component};
use veryl_metadata::Metadata;
use veryl_parser::ParolError;
use veryl_parser::resource_table::{self, PathId, TokenId};
use veryl_parser::token_range::TokenRange;
use veryl_parser::veryl_grammar_trait::*;
use veryl_parser::veryl_token::{Token, TokenSource};
use veryl_parser::veryl_walker::{Handler, HandlerPoint};

#[derive(Debug, Clone)]
pub(crate) struct IrInstEdge {
    pub parent_range: TokenRange,
    pub inst_token: Token,
    pub child_range: TokenRange,
}

/// Retained IR-derived insights per document without keeping full IR bodies alive.
#[derive(Debug, Default)]
pub(crate) struct IrInsights {
    /// Port clock domains resolved by IR lowering per declaration token.
    pub clock_domains: HashMap<TokenId, Option<ClockDomain>>,
    /// Instantiation edges recovered directly from specialized IR components.
    pub ir_instantiations: Vec<IrInstEdge>,
}

impl IrInsights {
    pub(crate) fn capture(path_id: PathId, ir: &ir::Ir) -> Self {
        let mut insights = Self::default();
        for component in &ir.components {
            if let Component::Module(module) = component {
                for (var_path, var_id) in &module.ports {
                    let Some(var) = module.variables.get(var_id) else {
                        continue;
                    };
                    if var.token.beg.source != path_id {
                        continue;
                    }
                    let cd = module.port_types.get(var_path).map(|(_, cd)| *cd);
                    insights
                        .clock_domains
                        .entry(var.token.beg.id)
                        .and_modify(|existing| {
                            if *existing != cd {
                                *existing = None;
                            }
                        })
                        .or_insert(cd);
                }

                for decl in &module.declarations {
                    if let ir::Declaration::Inst(inst) = decl
                        && inst.token.beg.source == path_id
                        && let Component::Module(child) = inst.component.as_ref()
                    {
                        insights.ir_instantiations.push(IrInstEdge {
                            parent_range: module.token,
                            inst_token: inst.token.beg,
                            child_range: child.token,
                        });
                    }
                }
            }
        }
        insights
    }
}

fn token_range_to_lsp(rope: &Rope, tr: TokenRange) -> Range {
    let start = byte_range(rope, tr.beg.pos as usize, tr.beg.length as usize).start;
    let end = byte_range(rope, tr.end.pos as usize, tr.end.length as usize).end;
    Range::new(start, end.max(start))
}

fn token_to_range(token: &Token, sources: &mut HashMap<PathId, Rope>) -> Option<Range> {
    let TokenSource::File { path, .. } = token.source else {
        return None;
    };
    let rope = if let Some(rope) = sources.get(&path) {
        rope
    } else {
        let text = token.source.get_text();
        let text = if !text.is_empty() {
            text
        } else {
            let path_val = resource_table::get_path_value(path)?;
            std::fs::read_to_string(path_val).ok()?
        };
        sources.insert(path, Rope::from_str(&text));
        sources.get(&path)?
    };
    Some(byte_range(rope, token.pos as usize, token.length as usize))
}

fn range_overlaps(a: Range, b: Range) -> bool {
    !(a.end < b.start || b.end < a.start)
}

fn format_inlay_ir_type(ir_type: &ir::Type) -> Option<String> {
    if matches!(ir_type.kind, ir::TypeKind::Unknown) {
        return None;
    }
    let named = match &ir_type.kind {
        ir::TypeKind::Struct(s) => symbol_table::get_rc(s.id).map(|sym| sym.token.text.to_string()),
        ir::TypeKind::Union(u) => symbol_table::get_rc(u.id).map(|sym| sym.token.text.to_string()),
        ir::TypeKind::Enum(e) => symbol_table::get_rc(e.id).map(|sym| sym.token.text.to_string()),
        _ => None,
    };
    if let Some(mut name) = named {
        if !ir_type.width().is_empty() {
            name.push_str(&format!("<{}>", ir_type.width()));
        }
        if !ir_type.array.is_empty() {
            name.push_str(&format!("[{}]", ir_type.array));
        }
        Some(name)
    } else {
        Some(ir_type.to_string())
    }
}

fn resolve_eval_for_token(token: &Token, evaluated: &EvaluatedInfo) -> Option<EvaluatedDecl> {
    if let Some(eval) = evaluated.get(None, token.id) {
        return Some(eval.clone());
    }
    if let Ok(resolved) = symbol_table::resolve(token)
        && let Some(eval) = evaluate_symbol_fallback(&resolved.found)
    {
        return Some(eval);
    }
    resolved_type_table::get(&token.id).map(|ir_type| EvaluatedDecl {
        ir_type: Some(ir_type),
        value: None,
        is_let: None,
    })
}

fn slice_source(rope: &Rope, tr: TokenRange) -> String {
    let start = tr.beg.pos as usize;
    let end = (tr.end.pos as usize + tr.end.length as usize).min(rope.len_bytes());
    if start >= end {
        return String::new();
    }
    let b0 = rope.byte_to_char(start);
    let b1 = rope.byte_to_char(end);
    rope.slice(b0..b1).to_string()
}

struct InlayHintCollector<'a> {
    rope: &'a Rope,
    filter_range: Range,
    evaluated: &'a EvaluatedInfo,
    insights: &'a IrInsights,
    point: HandlerPoint,
    loop_depth: usize,
    hints: Vec<InlayHint>,
    seen_positions: HashSet<(u32, u32, u8)>,
}

impl InlayHintCollector<'_> {
    fn push_hint(&mut self, hint: InlayHint, kind_tag: u8) {
        if !range_overlaps(Range::new(hint.position, hint.position), self.filter_range) {
            return;
        }
        let key = (hint.position.line, hint.position.character, kind_tag);
        if self.seen_positions.insert(key) {
            self.hints.push(hint);
        }
    }

    fn emit_inferred_type_hint(&mut self, id_tok: Token, has_explicit_type: bool) {
        if has_explicit_type {
            return;
        }
        let Some(eval) = resolve_eval_for_token(&id_tok, self.evaluated) else {
            return;
        };
        let Some(ir_type) = eval.ir_type.as_ref() else {
            return;
        };
        let Some(ty_str) = format_inlay_ir_type(ir_type) else {
            return;
        };
        let id_range = byte_range(self.rope, id_tok.pos as usize, id_tok.length as usize);
        let label = format!(": {ty_str}");
        let detail = format_width_detail(ir_type);
        let value = if self.loop_depth == 0 {
            eval.value.as_ref().and_then(format_ir_value)
        } else {
            None
        };
        self.push_hint(
            InlayHint {
                position: id_range.end,
                label: InlayHintLabel::String(label.clone()),
                kind: Some(InlayHintKind::TYPE),
                text_edits: Some(vec![TextEdit {
                    range: Range::new(id_range.end, id_range.end),
                    new_text: label,
                }]),
                tooltip: None,
                padding_left: None,
                padding_right: None,
                data: Some(json!({
                    "kind": "type",
                    "type": ty_str,
                    "detail": detail,
                    "value": value,
                })),
            },
            0,
        );
    }

    fn emit_evaluated_value_hint(&mut self, id_tok: Token, expr_range: TokenRange) {
        if self.loop_depth > 0 {
            return;
        }
        let Some(eval) = resolve_eval_for_token(&id_tok, self.evaluated) else {
            return;
        };
        let Some(val) = eval.value.as_ref() else {
            return;
        };
        let Some(formatted) = format_ir_value(val) else {
            return;
        };
        let rhs = slice_source(self.rope, expr_range);
        let rhs_trim = rhs.trim();
        let dec = val.format_dec();
        if rhs_trim == dec || rhs_trim.ends_with(&format!("'d{dec}")) {
            return;
        }
        let lsp_expr_range = token_range_to_lsp(self.rope, expr_range);
        let detail = eval.ir_type.as_ref().and_then(format_width_detail);
        self.push_hint(
            InlayHint {
                position: lsp_expr_range.end,
                label: InlayHintLabel::String(format!("= {formatted}")),
                kind: Some(InlayHintKind::TYPE),
                text_edits: None,
                tooltip: None,
                padding_left: Some(true),
                padding_right: None,
                data: Some(json!({
                    "kind": "value",
                    "value": formatted,
                    "detail": detail,
                })),
            },
            1,
        );
    }

    fn emit_call_param_hints(&mut self, callee_token: &Token, call: &FunctionCall) {
        let Some(list) = &call.function_call_opt else {
            return;
        };
        let Ok(callee_sym) = symbol_table::resolve(callee_token) else {
            return;
        };
        let VerylSymbolKind::Function(func) = &callee_sym.found.kind else {
            return;
        };
        let items: Vec<&ArgumentItem> = list.argument_list.as_ref().into();
        for (i, item) in items.iter().enumerate() {
            if item.argument_item_opt.is_some() {
                continue;
            }
            let Some(port) = func.ports.get(i) else {
                break;
            };
            let param_name = port.name().to_string();
            let expr_range = TokenRange::from(item.argument_expression.expression.as_ref());
            let arg_text = slice_source(self.rope, expr_range);
            if arg_text.trim() == param_name {
                continue;
            }
            let start = byte_range(
                self.rope,
                expr_range.beg.pos as usize,
                expr_range.beg.length as usize,
            )
            .start;
            let port_prop = port.property();
            let ty_str = format_veryl_type(&port_prop.r#type);
            self.push_hint(
                InlayHint {
                    position: start,
                    label: InlayHintLabel::String(format!("{param_name}:")),
                    kind: Some(InlayHintKind::PARAMETER),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: Some(true),
                    data: Some(json!({
                        "kind": "parameter",
                        "name": param_name,
                        "detail": format!("{} {}", port_prop.direction, ty_str),
                    })),
                },
                2,
            );
        }
    }

    fn emit_generic_arg_hints(&mut self, owner_tok: Token, args: &[&WithGenericArgumentItem]) {
        if args.is_empty() {
            return;
        }
        let Ok(resolved) = symbol_table::resolve(&owner_tok) else {
            return;
        };
        let generic_params = resolved.found.generic_parameters();
        for (i, item) in args.iter().enumerate() {
            let Some((param_id, _)) = generic_params.get(i) else {
                break;
            };
            let param_name = param_id.to_string();
            let item_range = TokenRange::from(*item);
            let item_text = slice_source(self.rope, item_range);
            if item_text.trim() == param_name {
                continue;
            }
            let start = byte_range(
                self.rope,
                item_range.beg.pos as usize,
                item_range.beg.length as usize,
            )
            .start;
            self.push_hint(
                InlayHint {
                    position: start,
                    label: InlayHintLabel::String(format!("{param_name}:")),
                    kind: Some(InlayHintKind::PARAMETER),
                    text_edits: None,
                    tooltip: None,
                    padding_left: None,
                    padding_right: Some(true),
                    data: Some(json!({
                        "kind": "generic_param",
                        "name": param_name,
                        "owner": resolved.found.token.text.to_string(),
                    })),
                },
                2,
            );
        }
    }
}

impl Handler for InlayHintCollector<'_> {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for InlayHintCollector<'_> {
    fn for_statement(&mut self, _arg: &ForStatement) -> Result<(), ParolError> {
        match self.point {
            HandlerPoint::Before => self.loop_depth += 1,
            HandlerPoint::After => self.loop_depth = self.loop_depth.saturating_sub(1),
        }
        Ok(())
    }

    fn generate_for_declaration(
        &mut self,
        _arg: &GenerateForDeclaration,
    ) -> Result<(), ParolError> {
        match self.point {
            HandlerPoint::Before => self.loop_depth += 1,
            HandlerPoint::After => self.loop_depth = self.loop_depth.saturating_sub(1),
        }
        Ok(())
    }

    fn let_declaration(&mut self, arg: &LetDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let id_tok = arg.identifier.identifier_token.token;
            self.emit_inferred_type_hint(id_tok, arg.let_declaration_opt.is_some());
            self.emit_evaluated_value_hint(id_tok, TokenRange::from(arg.expression.as_ref()));
        }
        Ok(())
    }

    fn let_statement(&mut self, arg: &LetStatement) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let id_tok = arg.identifier.identifier_token.token;
            self.emit_inferred_type_hint(id_tok, arg.let_statement_opt.is_some());
        }
        Ok(())
    }

    fn const_declaration(&mut self, arg: &ConstDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let id_tok = arg.identifier.identifier_token.token;
            self.emit_inferred_type_hint(id_tok, arg.const_declaration_opt.is_some());
            self.emit_evaluated_value_hint(id_tok, TokenRange::from(arg.expression.as_ref()));
        }
        Ok(())
    }

    fn with_parameter_item(&mut self, arg: &WithParameterItem) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point
            && let Some(opt) = &arg.with_parameter_item_opt
        {
            let id_tok = arg.identifier.identifier_token.token;
            self.emit_evaluated_value_hint(id_tok, TokenRange::from(opt.expression.as_ref()));
        }
        Ok(())
    }

    fn port_declaration_item(&mut self, arg: &PortDeclarationItem) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point
            && let PortDeclarationItemGroup::PortTypeConcrete(concrete) =
                arg.port_declaration_item_group.as_ref()
            && concrete.port_type_concrete.port_type_concrete_opt.is_none()
        {
            let id_tok = arg.identifier.identifier_token.token;
            let cd = self
                .insights
                .clock_domains
                .get(&id_tok.id)
                .copied()
                .flatten()
                .or_else(|| {
                    symbol_table::resolve(&id_tok)
                        .ok()
                        .and_then(|r| match &r.found.kind {
                            VerylSymbolKind::Port(p) => Some(p.clock_domain),
                            _ => None,
                        })
                });
            if let Some(ClockDomain::Inferred(cd_id)) = cd
                && let Some(cd_text) = format_clock_domain(&ClockDomain::Inferred(cd_id))
            {
                let short = cd_text.trim_end_matches(" (inferred)").to_string();
                let ty_start =
                    TokenRange::from(concrete.port_type_concrete.array_type.as_ref()).beg;
                let pos =
                    byte_range(self.rope, ty_start.pos as usize, ty_start.length as usize).start;
                self.push_hint(
                    InlayHint {
                        position: pos,
                        label: InlayHintLabel::String(short),
                        kind: Some(InlayHintKind::TYPE),
                        text_edits: None,
                        tooltip: None,
                        padding_left: None,
                        padding_right: Some(true),
                        data: Some(json!({
                            "kind": "clock_domain",
                            "detail": cd_text,
                        })),
                    },
                    3,
                );
            }
        }
        Ok(())
    }

    fn identifier_factor(&mut self, arg: &IdentifierFactor) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point
            && let Some(opt) = &arg.identifier_factor_opt
            && let IdentifierFactorOptGroup::FunctionCall(fc) =
                opt.identifier_factor_opt_group.as_ref()
        {
            let callee_range = TokenRange::from(arg.expression_identifier.as_ref());
            self.emit_call_param_hints(&callee_range.end, &fc.function_call);
        }
        Ok(())
    }

    fn identifier_statement(&mut self, arg: &IdentifierStatement) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point
            && let IdentifierStatementGroup::FunctionCall(fc) =
                arg.identifier_statement_group.as_ref()
        {
            let callee_range = TokenRange::from(arg.expression_identifier.as_ref());
            self.emit_call_param_hints(&callee_range.end, &fc.function_call);
        }
        Ok(())
    }

    fn scoped_identifier(&mut self, arg: &ScopedIdentifier) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            if let ScopedIdentifierGroup::IdentifierScopedIdentifierOpt(x) =
                arg.scoped_identifier_group.as_ref()
                && let Some(opt) = &x.scoped_identifier_opt
                && let Some(arg_opt) = &opt.with_generic_argument.with_generic_argument_opt
            {
                let items: Vec<&WithGenericArgumentItem> =
                    arg_opt.with_generic_argument_list.as_ref().into();
                self.emit_generic_arg_hints(x.identifier.identifier_token.token, &items);
            }
            for item in &arg.scoped_identifier_list {
                if let Some(opt) = &item.scoped_identifier_opt0
                    && let Some(arg_opt) = &opt.with_generic_argument.with_generic_argument_opt
                {
                    let items: Vec<&WithGenericArgumentItem> =
                        arg_opt.with_generic_argument_list.as_ref().into();
                    self.emit_generic_arg_hints(item.identifier.identifier_token.token, &items);
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn inlay_hints(
    veryl: Option<&Veryl>,
    rope: &Rope,
    range: Range,
    evaluated: &EvaluatedInfo,
    insights: &IrInsights,
) -> Vec<InlayHint> {
    let Some(veryl) = veryl else {
        return Vec::new();
    };
    let mut collector = InlayHintCollector {
        rope,
        filter_range: range,
        evaluated,
        insights,
        point: HandlerPoint::Before,
        loop_depth: 0,
        hints: Vec::new(),
        seen_positions: HashSet::new(),
    };
    walk_with_handler(&mut collector, veryl);
    collector.hints
}

pub(crate) fn resolve_inlay_hint(mut hint: InlayHint) -> InlayHint {
    if hint.tooltip.is_some() {
        return hint;
    }
    let Some(data) = hint.data.as_ref() else {
        return hint;
    };
    let mut lines = Vec::new();
    match data.get("kind").and_then(|v| v.as_str()) {
        Some("type") => {
            if let Some(ty) = data.get("type").and_then(|v| v.as_str()) {
                lines.push(format!("Inferred type: `{ty}`"));
            }
            if let Some(detail) = data.get("detail").and_then(|v| v.as_str()) {
                lines.push(width_markdown(detail));
            }
            if let Some(val) = data.get("value").and_then(|v| v.as_str()) {
                lines.push(format!("Value: `{val}`"));
            }
        }
        Some("value") => {
            if let Some(val) = data.get("value").and_then(|v| v.as_str()) {
                lines.push(format!("Evaluated constant: `{val}`"));
            }
            if let Some(detail) = data.get("detail").and_then(|v| v.as_str()) {
                lines.push(width_markdown(detail));
            }
        }
        Some("parameter") => {
            if let Some(name) = data.get("name").and_then(|v| v.as_str()) {
                lines.push(format!("Parameter `{name}`"));
            }
            if let Some(detail) = data.get("detail").and_then(|v| v.as_str()) {
                lines.push(format!("Signature: `{detail}`"));
            }
        }
        Some("generic_param") => {
            if let Some(name) = data.get("name").and_then(|v| v.as_str()) {
                if let Some(owner) = data.get("owner").and_then(|v| v.as_str()) {
                    lines.push(format!("Generic parameter `{name}` of `{owner}`"));
                } else {
                    lines.push(format!("Generic parameter `{name}`"));
                }
            }
        }
        Some("clock_domain") => {
            if let Some(detail) = data.get("detail").and_then(|v| v.as_str()) {
                lines.push(format!("Clock domain: `{detail}`"));
            }
        }
        _ => {}
    }
    if !lines.is_empty() {
        hint.tooltip = Some(InlayHintTooltip::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: lines.join("\n\n"),
        }));
    }
    hint
}

fn symbol_full_token_range(symbol: &Symbol) -> TokenRange {
    match &symbol.kind {
        VerylSymbolKind::Module(p) => p.range,
        VerylSymbolKind::Interface(p) => p.range,
        VerylSymbolKind::Package(p) => p.range,
        VerylSymbolKind::Function(p) => p.range,
        _ => TokenRange::from(&symbol.token),
    }
}

fn call_hierarchy_lsp_kind(kind: &VerylSymbolKind) -> Option<SymbolKind> {
    match kind {
        VerylSymbolKind::Function(_) => Some(SymbolKind::FUNCTION),
        VerylSymbolKind::Module(_) => Some(SymbolKind::MODULE),
        VerylSymbolKind::Interface(_) => Some(SymbolKind::INTERFACE),
        VerylSymbolKind::Package(_) => Some(SymbolKind::PACKAGE),
        _ => None,
    }
}

fn symbol_to_call_hierarchy_item(
    symbol: &Symbol,
    sources: &mut HashMap<PathId, Rope>,
) -> Option<CallHierarchyItem> {
    let kind = call_hierarchy_lsp_kind(&symbol.kind)?;
    let TokenSource::File { path, .. } = symbol.token.source else {
        return None;
    };
    let path_val = resource_table::get_path_value(path)?;
    let uri = Url::from_file_path(path_val)?;
    let selection_range = token_to_range(&symbol.token, sources)?;
    let rope = sources.get(&path)?;
    let full = symbol_full_token_range(symbol);
    let range = if full.beg.source == symbol.token.source && full.end.source == symbol.token.source
    {
        token_range_to_lsp(rope, full)
    } else {
        selection_range
    };
    let detail = if symbol.namespace.paths.is_empty() {
        Some(symbol.kind.to_kind_name())
    } else {
        Some(format!(
            "{} ({})",
            symbol.kind.to_kind_name(),
            symbol.namespace
        ))
    };
    Some(CallHierarchyItem {
        name: symbol.token.text.to_string(),
        kind,
        tags: None,
        detail,
        uri,
        range,
        selection_range,
        data: Some(json!({ "symbolId": symbol.id.0 })),
    })
}

fn resolve_call_hierarchy_symbol(item: &CallHierarchyItem) -> Option<Rc<Symbol>> {
    if let Some(id) = item
        .data
        .as_ref()
        .and_then(|d| d.get("symbolId"))
        .and_then(|v| v.as_u64())
    {
        return symbol_table::get_all()
            .into_iter()
            .find(|s| s.id.0 == id as usize)
            .map(Rc::new);
    }
    let path = item.uri.to_file_path()?;
    let path_id = resource_table::get_path_id(path.to_path_buf())?;
    symbol_table::get_filtered(|s| {
        s.token.source == path_id && s.token.text.to_string() == item.name
    })
    .into_iter()
    .next()
}

pub(crate) fn prepare_call_hierarchy(
    symbol: &Symbol,
    sources: &mut HashMap<PathId, Rope>,
) -> Option<Vec<CallHierarchyItem>> {
    let target = match &symbol.kind {
        VerylSymbolKind::Instance(inst) => {
            let path_ns =
                GenericSymbolPathNamespace(inst.type_name.clone(), symbol.namespace.clone());
            let resolved = symbol_table::resolve(&path_ns).ok()?;
            resolved.found.clone()
        }
        _ => symbol_table::get_rc(symbol.id)?,
    };
    let item = symbol_to_call_hierarchy_item(&target, sources)?;
    Some(vec![item])
}

fn find_enclosing_container(
    namespace: &veryl_analyzer::namespace::Namespace,
    file_symbols: &[Rc<Symbol>],
) -> Option<Rc<Symbol>> {
    // Match the longest container whose `inner_namespace()` prefixes `namespace`.
    file_symbols
        .iter()
        .filter(|sym| {
            matches!(
                sym.kind,
                VerylSymbolKind::Function(_)
                    | VerylSymbolKind::Module(_)
                    | VerylSymbolKind::Interface(_)
                    | VerylSymbolKind::Package(_)
            ) && namespace.included(&sym.inner_namespace())
        })
        .max_by_key(|sym| {
            let depth = sym.inner_namespace().paths.len();
            let func_bonus = usize::from(matches!(sym.kind, VerylSymbolKind::Function(_)));
            (depth, func_bonus)
        })
        .cloned()
}

fn resolve_path_in_symbol(path: &GenericSymbolPath, scope_sym: &Symbol) -> Option<Rc<Symbol>> {
    let inner_req = GenericSymbolPathNamespace(path.clone(), scope_sym.inner_namespace());
    let outer_req = GenericSymbolPathNamespace(path.clone(), scope_sym.namespace.clone());
    symbol_table::resolve(&inner_req)
        .or_else(|_| symbol_table::resolve(&outer_req))
        .ok()
        .map(|r| r.found.clone())
}

pub(crate) fn call_hierarchy_incoming(
    item: &CallHierarchyItem,
    references: &HashMap<SymbolId, Vec<Token>>,
    sources: &mut HashMap<PathId, Rope>,
) -> Vec<CallHierarchyIncomingCall> {
    let Some(target) = resolve_call_hierarchy_symbol(item) else {
        return Vec::new();
    };
    let all_symbols: Vec<Rc<Symbol>> = symbol_table::get_all().into_iter().map(Rc::new).collect();
    let mut by_file: HashMap<PathId, Vec<Rc<Symbol>>> = HashMap::new();
    for sym in &all_symbols {
        if let TokenSource::File { path, .. } = sym.token.source {
            by_file.entry(path).or_default().push(sym.clone());
        }
    }

    let mut grouped: BTreeMap<usize, (Rc<Symbol>, Vec<Range>)> = BTreeMap::new();
    let mut push_edge = |caller: Rc<Symbol>, range: Range| {
        grouped
            .entry(caller.id.0)
            .or_insert_with(|| (caller, Vec::new()))
            .1
            .push(range);
    };

    match &target.kind {
        VerylSymbolKind::Function(_) => {
            let mut seen_call_tokens: HashSet<(PathId, u32)> = HashSet::new();
            for sym in &all_symbols {
                let VerylSymbolKind::Function(func) = &sym.kind else {
                    continue;
                };
                for site in &func.call_sites {
                    let Some(callee) = resolve_path_in_symbol(&site.callee, sym) else {
                        continue;
                    };
                    if callee.id == target.id {
                        let TokenSource::File { path, .. } = site.range.beg.source else {
                            continue;
                        };
                        seen_call_tokens.insert((path, site.range.beg.pos));
                        if let Some(range) = token_to_range(&site.callee.range.end, sources) {
                            push_edge(sym.clone(), range);
                        }
                    }
                }
            }

            if let Some(refs) = references.get(&target.id) {
                for tok in refs {
                    let TokenSource::File { path, .. } = tok.source else {
                        continue;
                    };
                    if tok.id == target.token.id || seen_call_tokens.contains(&(path, tok.pos)) {
                        continue;
                    }
                    let Some((sc, ctx)) = scope::token_scope(tok.id) else {
                        continue;
                    };
                    let ns = scope::namespace(sc, &ctx);
                    let Some(file_syms) = by_file.get(&path) else {
                        continue;
                    };
                    if let Some(caller) = find_enclosing_container(&ns, file_syms)
                        && let Some(range) = token_to_range(tok, sources)
                    {
                        push_edge(caller, range);
                    }
                }
            }
        }
        VerylSymbolKind::Module(_) | VerylSymbolKind::Interface(_) => {
            for sym in &all_symbols {
                let VerylSymbolKind::Instance(inst) = &sym.kind else {
                    continue;
                };
                let req = GenericSymbolPathNamespace(inst.type_name.clone(), sym.namespace.clone());
                let Ok(resolved) = symbol_table::resolve(&req) else {
                    continue;
                };
                if resolved.found.id != target.id {
                    continue;
                }
                let TokenSource::File { path, .. } = sym.token.source else {
                    continue;
                };
                let Some(file_syms) = by_file.get(&path) else {
                    continue;
                };
                if let Some(container) = find_enclosing_container(&sym.namespace, file_syms)
                    && let Some(range) = token_to_range(&sym.token, sources)
                {
                    push_edge(container, range);
                }
            }
        }
        _ => {}
    }

    grouped
        .into_values()
        .filter_map(|(caller, mut from_ranges)| {
            from_ranges.sort_by_key(|r| (r.start.line, r.start.character));
            from_ranges.dedup();
            let from = symbol_to_call_hierarchy_item(&caller, sources)?;
            Some(CallHierarchyIncomingCall { from, from_ranges })
        })
        .collect()
}

pub(crate) fn call_hierarchy_outgoing(
    item: &CallHierarchyItem,
    ir_insights: &[&IrInsights],
    sources: &mut HashMap<PathId, Rope>,
) -> Vec<CallHierarchyOutgoingCall> {
    let Some(source) = resolve_call_hierarchy_symbol(item) else {
        return Vec::new();
    };
    let mut grouped: BTreeMap<usize, (Rc<Symbol>, Vec<Range>)> = BTreeMap::new();
    let mut push_edge = |callee: Rc<Symbol>, range: Range| {
        grouped
            .entry(callee.id.0)
            .or_insert_with(|| (callee, Vec::new()))
            .1
            .push(range);
    };

    match &source.kind {
        VerylSymbolKind::Function(func) => {
            for site in &func.call_sites {
                let Some(callee) = resolve_path_in_symbol(&site.callee, &source) else {
                    continue;
                };
                if let Some(range) = token_to_range(&site.callee.range.end, sources) {
                    push_edge(callee, range);
                }
            }
        }
        VerylSymbolKind::Module(_) | VerylSymbolKind::Interface(_) => {
            let inner = source.inner_namespace();
            let all_symbols: Vec<Rc<Symbol>> =
                symbol_table::get_all().into_iter().map(Rc::new).collect();
            for sym in &all_symbols {
                if !sym.namespace.included(&inner) {
                    continue;
                }
                if let VerylSymbolKind::Instance(inst) = &sym.kind {
                    let req =
                        GenericSymbolPathNamespace(inst.type_name.clone(), sym.namespace.clone());
                    if let Ok(resolved) = symbol_table::resolve(&req)
                        && let Some(range) = token_to_range(&sym.token, sources)
                    {
                        push_edge(resolved.found.clone(), range);
                    }
                }
            }

            // Augment with IR-captured specialized instantiations when present.
            let source_range = symbol_full_token_range(&source);
            for insights in ir_insights {
                for edge in &insights.ir_instantiations {
                    if edge.parent_range != source_range {
                        continue;
                    }
                    if let Some(child_sym) = all_symbols.iter().find(|s| {
                        matches!(s.kind, VerylSymbolKind::Module(_))
                            && symbol_full_token_range(s) == edge.child_range
                    }) && let Some(range) = token_to_range(&edge.inst_token, sources)
                    {
                        push_edge(child_sym.clone(), range);
                    }
                }
            }
        }
        _ => {}
    }

    grouped
        .into_values()
        .filter_map(|(callee, mut from_ranges)| {
            from_ranges.sort_by_key(|r| (r.start.line, r.start.character));
            from_ranges.dedup();
            let to = symbol_to_call_hierarchy_item(&callee, sources)?;
            Some(CallHierarchyOutgoingCall { to, from_ranges })
        })
        .collect()
}

pub(crate) fn code_lenses(
    path_id: PathId,
    rope: &Rope,
    references: &HashMap<SymbolId, Vec<Token>>,
) -> Vec<CodeLens> {
    let mut lenses = Vec::new();
    let mut symbols = symbol_table::get_filtered(|s| s.token.source == path_id);
    symbols.sort_by_key(|s| (s.token.pos, s.id.0));

    for symbol in symbols {
        let range = byte_range(
            rope,
            symbol.token.pos as usize,
            symbol.token.length as usize,
        );
        let ref_count = references
            .get(&symbol.id)
            .map(|refs| refs.iter().filter(|t| t.id != symbol.token.id).count())
            .unwrap_or(0);

        let noun = match &symbol.kind {
            VerylSymbolKind::Module(m) => {
                if let Some(test) = &m.test {
                    let test_label = if test.ignored {
                        format!("#[test] {} (ignored)", symbol.token.text)
                    } else {
                        format!("#[test] {}", symbol.token.text)
                    };
                    lenses.push(CodeLens {
                        range,
                        command: Some(Command {
                            title: test_label,
                            command: String::new(),
                            arguments: Some(vec![json!(symbol.token.text.to_string())]),
                        }),
                        data: Some(
                            json!({ "kind": "test", "name": symbol.token.text.to_string() }),
                        ),
                    });
                }
                Some(if ref_count == 1 {
                    "reference"
                } else {
                    "references"
                })
            }
            VerylSymbolKind::Interface(_)
            | VerylSymbolKind::Package(_)
            | VerylSymbolKind::Function(_)
            | VerylSymbolKind::Struct(_)
            | VerylSymbolKind::Enum(_) => Some(if ref_count == 1 {
                "reference"
            } else {
                "references"
            }),
            VerylSymbolKind::Test(test) => {
                let test_label = if test.ignored {
                    format!("#[test] {} (ignored)", symbol.token.text)
                } else {
                    format!("#[test] {}", symbol.token.text)
                };
                lenses.push(CodeLens {
                    range,
                    command: Some(Command {
                        title: test_label,
                        command: String::new(),
                        arguments: Some(vec![json!(symbol.token.text.to_string())]),
                    }),
                    data: Some(json!({ "kind": "test", "name": symbol.token.text.to_string() })),
                });
                None
            }
            _ => None,
        };

        if let Some(noun) = noun {
            lenses.push(CodeLens {
                range,
                command: Some(Command {
                    title: format!("{ref_count} {noun}"),
                    command: String::new(),
                    arguments: None,
                }),
                data: Some(json!({
                    "kind": "references",
                    "symbolId": symbol.id.0,
                    "count": ref_count,
                })),
            });
        }
    }

    lenses
}

pub(crate) fn resolve_code_lens(
    mut lens: CodeLens,
    references: &HashMap<SymbolId, Vec<Token>>,
) -> CodeLens {
    if lens.command.is_some() {
        return lens;
    }
    let Some(data) = lens.data.as_ref() else {
        return lens;
    };
    if data.get("kind").and_then(|v| v.as_str()) == Some("references")
        && let Some(sym_id) = data.get("symbolId").and_then(|v| v.as_u64())
    {
        let count = symbol_table::get_all()
            .into_iter()
            .find(|s| s.id.0 == sym_id as usize)
            .and_then(|s| {
                references
                    .get(&s.id)
                    .map(|refs| refs.iter().filter(|t| t.id != s.token.id).count())
            })
            .or_else(|| {
                data.get("count")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
            })
            .unwrap_or(0);
        let noun = if count == 1 {
            "reference"
        } else {
            "references"
        };
        lens.command = Some(Command {
            title: format!("{count} {noun}"),
            command: String::new(),
            arguments: None,
        });
    }
    lens
}

pub(crate) fn inactive_ifdef_diagnostics(path_id: PathId, rope: &Rope) -> Vec<Diagnostic> {
    let entries = attribute_table::export_by_path(path_id);
    if entries.is_empty() {
        return Vec::new();
    }

    let mut by_span: BTreeMap<(u32, u32), (TokenRange, Vec<Attribute>)> = BTreeMap::new();
    for (range, attr) in entries {
        if !attr.is_ifdef() {
            continue;
        }
        by_span
            .entry((range.beg.pos, range.end.pos + range.end.length))
            .or_insert_with(|| (range, Vec::new()))
            .1
            .push(attr);
    }

    let mut diags = Vec::new();
    for (_, (tr, attrs)) in by_span {
        let define_context = DefineContext::from(attrs.as_slice());
        if !symbol_table::is_active(&define_context) {
            let desc = attrs
                .iter()
                .map(|a| format!("#[{a}]"))
                .collect::<Vec<_>>()
                .join(" ");
            diags.push(Diagnostic {
                range: token_range_to_lsp(rope, tr),
                severity: Some(DiagnosticSeverity::HINT),
                code: Some(NumberOrString::String("inactive_ifdef".to_string())),
                source: Some("veryl-ls".to_string()),
                message: format!("Inactive conditional compilation branch ({desc})"),
                tags: Some(vec![DiagnosticTag::UNNECESSARY]),
                ..Default::default()
            });
        }
    }
    diags
}

struct IncludeFinder<'a> {
    doc_dir: &'a Path,
    offset: usize,
    point: HandlerPoint,
    found: Option<Location>,
}

impl Handler for IncludeFinder<'_> {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for IncludeFinder<'_> {
    fn include_declaration(&mut self, arg: &IncludeDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let tok = arg.string_literal.string_literal_token.token;
            let start = tok.pos as usize;
            let end = start + tok.length as usize;
            if self.offset >= start && self.offset <= end {
                let raw = tok.text.to_string();
                if let Some(rel) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                    let target = self.doc_dir.join(rel);
                    let resolved = target.canonicalize().unwrap_or(target);
                    if resolved.exists()
                        && let Some(uri) = Url::from_file_path(&resolved)
                    {
                        self.found = Some(Location::new(
                            uri,
                            Range::new(Position::new(0, 0), Position::new(0, 0)),
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn resolve_include_target(
    veryl: &Veryl,
    doc_path: &Path,
    rope: &Rope,
    position: Position,
) -> Option<Location> {
    let doc_dir = doc_path.parent()?;
    let offset = crate::coordinates::position_to_byte(rope, position);
    let mut finder = IncludeFinder {
        doc_dir,
        offset,
        point: HandlerPoint::Before,
        found: None,
    };
    walk_with_handler(&mut finder, veryl);
    finder.found
}

pub(crate) fn resolve_sv_definition(symbol: &Symbol, metadata: &Metadata) -> Option<Location> {
    if !matches!(symbol.kind, VerylSymbolKind::SystemVerilog) {
        return None;
    }
    let needle = symbol.token.text.to_string();
    let root = metadata.metadata_path.parent()?;
    let keywords = [
        "module",
        "interface",
        "package",
        "function",
        "task",
        "class",
        "struct",
        "enum",
        "typedef",
    ];

    for fileset in &metadata.sv.filesets {
        let base = fileset
            .root
            .as_ref()
            .map(|r| {
                if r.is_absolute() {
                    r.clone()
                } else {
                    root.join(r)
                }
            })
            .unwrap_or_else(|| root.to_path_buf());
        for rel_file in &fileset.files {
            let sv_path = if rel_file.is_absolute() {
                rel_file.clone()
            } else {
                base.join(rel_file)
            };
            let Ok(text) = std::fs::read_to_string(&sv_path) else {
                continue;
            };
            for (line_idx, line) in text.lines().enumerate() {
                for kw in keywords {
                    if line.contains(kw)
                        && let Some(col) = find_word_in_line(line, &needle)
                        && let Some(uri) = Url::from_file_path(&sv_path)
                    {
                        return Some(Location::new(
                            uri,
                            Range::new(
                                Position::new(line_idx as u32, col as u32),
                                Position::new(line_idx as u32, (col + needle.len()) as u32),
                            ),
                        ));
                    }
                }
            }
        }
    }
    None
}

fn find_word_in_line(line: &str, word: &str) -> Option<usize> {
    let mut start = 0;
    while let Some(pos) = line[start..].find(word) {
        let idx = start + pos;
        let before_ok = idx == 0
            || !line[..idx]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let end = idx + word.len();
        let after_ok = end == line.len()
            || !line[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if before_ok && after_ok {
            return Some(idx);
        }
        start = idx + word.len();
    }
    None
}
