use crate::completion::{extract_dot_receiver_chain, resolve_member_chain};
use crate::coordinates::{byte_range, position_to_byte};
use crate::hover::{component_documentation, format_veryl_type, stringify_expr};
use crate::outline::walk_with_handler;
use ropey::Rope;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Diagnostic, Documentation, MarkupContent,
    MarkupKind, NumberOrString, ParameterInformation, ParameterLabel, Position, Range,
    SignatureHelp, SignatureInformation, TextEdit, WorkspaceEdit,
};
use veryl_analyzer::component_manifest_table;
use veryl_analyzer::namespace::Namespace;
use veryl_analyzer::symbol::{Direction, Symbol, SymbolKind as VerylSymbolKind, TbComponentKind};
use veryl_analyzer::symbol_path::SymbolPath;
use veryl_analyzer::symbol_table;
use veryl_parser::ParolError;
use veryl_parser::resource_table;
use veryl_parser::token_range::TokenRange;
use veryl_parser::veryl_grammar_trait::*;
use veryl_parser::veryl_walker::{Handler, HandlerPoint};

fn ranges_overlap(a: Range, b: Range) -> bool {
    a.start <= b.end && b.start <= a.end
}

fn slice_rope_range(rope: &Rope, range: Range) -> String {
    let start = position_to_byte(rope, range.start);
    let end = position_to_byte(rope, range.end).max(start);
    rope.byte_slice(start..end).to_string()
}

fn line_indent(rope: &Rope, line: u32) -> String {
    let Some(slice) = rope.get_line(line as usize) else {
        return String::new();
    };
    slice
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect()
}

fn single_file_action(
    title: String,
    kind: CodeActionKind,
    is_preferred: bool,
    diagnostic: Option<&Diagnostic>,
    uri: &Url,
    edits: Vec<TextEdit>,
) -> CodeActionOrCommand {
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);
    CodeActionOrCommand::CodeAction(CodeAction {
        title,
        kind: Some(kind),
        diagnostics: diagnostic.map(|d| vec![d.clone()]),
        edit: Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }),
        command: None,
        is_preferred: is_preferred.then_some(true),
        disabled: None,
        data: None,
    })
}

struct ImportAnchorFinder {
    offset: usize,
    point: HandlerPoint,
    best_insert_pos: Option<usize>,
}

impl Handler for ImportAnchorFinder {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl ImportAnchorFinder {
    fn check_container(&mut self, tr: TokenRange, l_brace_end: usize) {
        if let HandlerPoint::Before = self.point {
            let beg = tr.beg.pos as usize;
            let end = tr.end.pos as usize + tr.end.length as usize;
            if beg <= self.offset && self.offset <= end {
                self.best_insert_pos = Some(l_brace_end);
            }
        }
    }
}

impl VerylGrammarTrait for ImportAnchorFinder {
    fn module_declaration(&mut self, arg: &ModuleDeclaration) -> Result<(), ParolError> {
        let tok = arg.l_brace.l_brace_token.token;
        self.check_container(arg.into(), tok.pos as usize + tok.length as usize);
        Ok(())
    }

    fn interface_declaration(&mut self, arg: &InterfaceDeclaration) -> Result<(), ParolError> {
        let tok = arg.l_brace.l_brace_token.token;
        self.check_container(arg.into(), tok.pos as usize + tok.length as usize);
        Ok(())
    }

    fn package_declaration(&mut self, arg: &PackageDeclaration) -> Result<(), ParolError> {
        let tok = arg.l_brace.l_brace_token.token;
        self.check_container(arg.into(), tok.pos as usize + tok.length as usize);
        Ok(())
    }
}

struct InstPortEditFinder<'a> {
    rope: &'a Rope,
    cursor_byte: usize,
    point: HandlerPoint,
    active_ns: Option<&'a Namespace>,
    action: Option<(String, TextEdit)>,
}

impl Handler for InstPortEditFinder<'_> {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for InstPortEditFinder<'_> {
    fn component_instantiation(&mut self, arg: &ComponentInstantiation) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let tr: TokenRange = arg.into();
            let beg = tr.beg.pos as usize;
            let end = tr.end.pos as usize + tr.end.length as usize;
            if !(beg <= self.cursor_byte && self.cursor_byte <= end) {
                return Ok(());
            }
            let Some(ns) = self.active_ns else {
                return Ok(());
            };
            let mut segs = vec![arg.scoped_identifier.identifier().token.text];
            for s in &arg.scoped_identifier.scoped_identifier_list {
                segs.push(s.identifier.identifier_token.token.text);
            }
            let path = SymbolPath::new(&segs);
            let Ok(resolved) = symbol_table::resolve((&path, ns)) else {
                return Ok(());
            };
            let mut target = Rc::clone(&resolved.found);
            if let VerylSymbolKind::GenericInstance(gi) = &target.kind
                && let Some(base) = symbol_table::get_rc(gi.base)
            {
                target = base;
            }
            let VerylSymbolKind::Module(module) = &target.kind else {
                return Ok(());
            };

            let mut connected = HashSet::new();
            let mut existing_nonempty = false;
            if let Some(opt2) = &arg.component_instantiation_opt2 {
                if let Some(port_opt) = &opt2.inst_port.inst_port_opt {
                    let items: Vec<&InstPortItem> = port_opt.inst_port_list.as_ref().into();
                    existing_nonempty = !items.is_empty();
                    for item in items {
                        connected.insert(item.identifier.identifier_token.token.text);
                    }
                }
                let missing: Vec<String> = module
                    .ports
                    .iter()
                    .filter(|p| !connected.contains(&p.name()))
                    .map(|p| p.name().to_string())
                    .collect();
                if missing.is_empty() {
                    return Ok(());
                }
                let rparen = opt2.inst_port.r_paren.r_paren_token.token;
                let pos = byte_range(self.rope, rparen.pos as usize, 0).start;
                let prefix = if existing_nonempty { ", " } else { "" };
                let inst_name = arg.identifier.identifier_token.to_string();
                self.action = Some((
                    inst_name,
                    TextEdit {
                        range: Range::new(pos, pos),
                        new_text: format!("{prefix}{}", missing.join(", ")),
                    },
                ));
            } else {
                let missing: Vec<String> =
                    module.ports.iter().map(|p| p.name().to_string()).collect();
                if missing.is_empty() {
                    return Ok(());
                }
                let end_byte = tr.end.pos as usize + tr.end.length as usize;
                let pos = byte_range(self.rope, end_byte, 0).start;
                let inst_name = arg.identifier.identifier_token.to_string();
                self.action = Some((
                    inst_name,
                    TextEdit {
                        range: Range::new(pos, pos),
                        new_text: format!(" ({})", missing.join(", ")),
                    },
                ));
            }
        }
        Ok(())
    }
}

pub(crate) fn code_actions(
    url: &Url,
    rope: &Rope,
    veryl: Option<&Veryl>,
    range: Range,
    diagnostics: &[Diagnostic],
    active_ns: Option<&Namespace>,
) -> Vec<CodeActionOrCommand> {
    let mut actions = Vec::new();

    for diag in diagnostics {
        if !ranges_overlap(diag.range, range) {
            continue;
        }
        let Some(NumberOrString::String(code)) = &diag.code else {
            continue;
        };
        match code.as_str() {
            "unused_variable" => {
                let ident = slice_rope_range(rope, diag.range);
                let renamed = diag
                    .data
                    .as_ref()
                    .and_then(|d| d.get("unusedRename"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .or_else(|| (!ident.starts_with('_')).then(|| format!("_{ident}")));
                if let Some(new_name) = renamed {
                    actions.push(single_file_action(
                        format!("Rename unused variable to `{new_name}`"),
                        CodeActionKind::QUICKFIX,
                        true,
                        Some(diag),
                        url,
                        vec![TextEdit {
                            range: diag.range,
                            new_text: new_name,
                        }],
                    ));
                }
                let indent = line_indent(rope, diag.range.start.line);
                let line_start = Position::new(diag.range.start.line, 0);
                actions.push(single_file_action(
                    "Allow `unused_variable` with `#[allow(unused_variable)]`".to_string(),
                    CodeActionKind::QUICKFIX,
                    false,
                    Some(diag),
                    url,
                    vec![TextEdit {
                        range: Range::new(line_start, line_start),
                        new_text: format!("{indent}#[allow(unused_variable)]\n"),
                    }],
                ));
            }
            "wrong_seperator" => {
                let sep = slice_rope_range(rope, diag.range);
                let valid = if sep == "." {
                    Some("::")
                } else if sep == "::" {
                    Some(".")
                } else {
                    None
                };
                if let Some(valid) = valid {
                    actions.push(single_file_action(
                        format!("Replace `{sep}` with `{valid}`"),
                        CodeActionKind::QUICKFIX,
                        true,
                        Some(diag),
                        url,
                        vec![TextEdit {
                            range: diag.range,
                            new_text: valid.to_string(),
                        }],
                    ));
                }
            }
            "unused_return" => {
                actions.push(single_file_action(
                    "Assign unused return value to `let _`".to_string(),
                    CodeActionKind::QUICKFIX,
                    true,
                    Some(diag),
                    url,
                    vec![TextEdit {
                        range: Range::new(diag.range.start, diag.range.start),
                        new_text: "let _ = ".to_string(),
                    }],
                ));
            }
            "undefined_identifier" => {
                let ident = slice_rope_range(rope, diag.range);
                if !ident.is_empty()
                    && let Some(ident_id) = resource_table::get_str_id(ident.clone())
                {
                    let mut seen_qualifiers = HashSet::new();
                    let candidates = symbol_table::get_filtered(|sym| {
                        sym.token.text == ident_id
                            && sym.namespace.paths.len() >= 2
                            && !matches!(sym.kind, VerylSymbolKind::EnumMemberMangled)
                    });
                    for sym in candidates {
                        let ns_str = sym
                            .namespace
                            .paths
                            .iter()
                            .skip(1)
                            .map(|s| s.to_string())
                            .collect::<Vec<_>>()
                            .join("::");
                        if ns_str.is_empty() || !seen_qualifiers.insert(ns_str.clone()) {
                            continue;
                        }
                        let qualified = format!("{ns_str}::{ident}");
                        actions.push(single_file_action(
                            format!("Qualify as `{qualified}`"),
                            CodeActionKind::QUICKFIX,
                            false,
                            Some(diag),
                            url,
                            vec![TextEdit {
                                range: diag.range,
                                new_text: qualified.clone(),
                            }],
                        ));
                        if let Some(veryl) = veryl {
                            let mut anchor = ImportAnchorFinder {
                                offset: position_to_byte(rope, diag.range.start),
                                point: HandlerPoint::Before,
                                best_insert_pos: None,
                            };
                            walk_with_handler(&mut anchor, veryl);
                            if let Some(insert_byte) = anchor.best_insert_pos {
                                let insert_pos = byte_range(rope, insert_byte, 0).start;
                                let indent = format!("{}    ", line_indent(rope, insert_pos.line));
                                actions.push(single_file_action(
                                    format!("Import `{qualified}`"),
                                    CodeActionKind::QUICKFIX,
                                    false,
                                    Some(diag),
                                    url,
                                    vec![TextEdit {
                                        range: Range::new(insert_pos, insert_pos),
                                        new_text: format!("\n{indent}import {qualified};"),
                                    }],
                                ));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(veryl) = veryl {
        let cursor_byte = position_to_byte(rope, range.start);
        let mut finder = InstPortEditFinder {
            rope,
            cursor_byte,
            point: HandlerPoint::Before,
            active_ns,
            action: None,
        };
        walk_with_handler(&mut finder, veryl);
        if let Some((inst_name, edit)) = finder.action {
            actions.push(single_file_action(
                format!("Connect missing ports on `{inst_name}`"),
                CodeActionKind::REFACTOR,
                false,
                None,
                url,
                vec![edit],
            ));
        }
    }

    actions
}

struct CallContext {
    open_paren_byte: usize,
    comma_count: u32,
    named_arg: Option<String>,
}

fn find_enclosing_call(text: &str, cursor_byte: usize) -> Option<CallContext> {
    let bytes = text.as_bytes();
    let limit = cursor_byte.min(bytes.len());
    let mut i = limit;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut brace_depth = 0usize;
    let mut commas = 0u32;
    let mut first_arg_boundary = limit;
    let mut saw_boundary = false;

    while i > 0 {
        i -= 1;
        match bytes[i] {
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                    if !saw_boundary {
                        first_arg_boundary = i + 1;
                    }
                    let arg_slice = text[first_arg_boundary..limit].trim();
                    let named_arg = arg_slice.split_once(':').and_then(|(lhs, _)| {
                        let name = lhs.trim();
                        (!name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
                            .then(|| name.to_string())
                    });
                    return Some(CallContext {
                        open_paren_byte: i,
                        comma_count: commas,
                        named_arg,
                    });
                }
                paren_depth = paren_depth.saturating_sub(1);
            }
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = bracket_depth.saturating_sub(1),
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth == 0 {
                    return None;
                }
                brace_depth -= 1;
            }
            b';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                return None;
            }
            b',' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                if !saw_boundary {
                    first_arg_boundary = i + 1;
                    saw_boundary = true;
                }
                commas += 1;
            }
            _ => {}
        }
    }
    None
}

fn extract_scoped_ident_before(before_paren: &str) -> Option<Vec<String>> {
    let trimmed = before_paren.trim_end();
    let bytes = trimmed.as_bytes();
    let mut i = bytes.len();
    let mut segments = Vec::new();
    loop {
        if i > 0 && bytes[i - 1] == b'>' {
            let mut depth = 1usize;
            i -= 1;
            while i > 0 && depth > 0 {
                i -= 1;
                if bytes[i] == b'>' {
                    depth += 1;
                } else if bytes[i] == b'<' {
                    depth -= 1;
                }
            }
            if depth > 0 {
                return None;
            }
            if i >= 2 && &bytes[i - 2..i] == b"::" {
                i -= 2;
            }
        }
        let end = i;
        while i > 0 {
            let b = bytes[i - 1];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                i -= 1;
            } else {
                break;
            }
        }
        if i == end {
            break;
        }
        segments.push(trimmed[i..end].to_string());
        if i >= 2 && &bytes[i - 2..i] == b"::" {
            i -= 2;
            continue;
        }
        break;
    }
    if segments.is_empty() {
        return None;
    }
    segments.reverse();
    Some(segments)
}

fn build_signature_info(
    label_prefix: &str,
    params: &[(String, String)],
    ret_suffix: &str,
    doc: Option<Documentation>,
    ctx: &CallContext,
) -> SignatureHelp {
    let mut label = format!("{label_prefix}(");
    let mut param_infos = Vec::with_capacity(params.len());
    for (idx, (name, display)) in params.iter().enumerate() {
        if idx > 0 {
            label.push_str(", ");
        }
        let start = label.encode_utf16().count() as u32;
        label.push_str(display);
        let end = label.encode_utf16().count() as u32;
        param_infos.push((
            name,
            ParameterInformation {
                label: ParameterLabel::LabelOffsets([start, end]),
                documentation: None,
            },
        ));
    }
    label.push(')');
    label.push_str(ret_suffix);

    let active_parameter = if let Some(named) = &ctx.named_arg {
        param_infos
            .iter()
            .position(|(name, _)| *name == named)
            .map(|i| i as u32)
    } else if !param_infos.is_empty() {
        Some(ctx.comma_count.min((param_infos.len() - 1) as u32))
    } else {
        None
    };

    SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation: doc,
            parameters: Some(param_infos.into_iter().map(|(_, p)| p).collect()),
            active_parameter,
        }],
        active_signature: Some(0),
        active_parameter,
    }
}

fn inst_target_in_stmt(stmt: &str) -> Option<(Vec<String>, bool)> {
    let trimmed = stmt.trim_start();
    if !(trimmed.starts_with("inst ") || trimmed.starts_with("inst\t")) {
        return None;
    }
    let after_colon = trimmed.split_once(':')?.1.trim_start();
    // Skip optional clock domain `'clk `
    let after_cd = if let Some(rest) = after_colon.strip_prefix('\'') {
        rest.split_once(char::is_whitespace)?.1.trim_start()
    } else {
        after_colon
    };
    let is_param_list = trimmed.trim_end().ends_with('#');
    let target_text = after_cd
        .split(|c: char| c.is_whitespace() || matches!(c, '#' | '[' | '('))
        .next()?
        .trim();
    if target_text.is_empty() {
        return None;
    }
    let segs = extract_scoped_ident_before(target_text)?;
    Some((segs, is_param_list))
}

pub(crate) fn signature_help(
    rope: &Rope,
    position: Position,
    active_ns: Option<&Namespace>,
) -> Option<SignatureHelp> {
    let text = rope.to_string();
    let cursor_byte = position_to_byte(rope, position);
    let ctx = find_enclosing_call(&text, cursor_byte)?;
    let before_paren = &text[..ctx.open_paren_byte];
    let stmt_start = before_paren
        .rfind([';', '{', '}'])
        .map(|i| i + 1)
        .unwrap_or(0);
    let stmt = &before_paren[stmt_start..];
    let ns = active_ns.cloned().unwrap_or_default();

    // 1. Module / Interface / Component instantiation `#(...)` or `(...)`
    if let Some((target_segs, is_param_list)) = inst_target_in_stmt(stmt) {
        let parts: Vec<_> = target_segs
            .iter()
            .map(|s| resource_table::insert_str(s))
            .collect();
        let path = SymbolPath::new(&parts);
        let mut sym = Rc::clone(&symbol_table::resolve((&path, &ns)).ok()?.found);
        if let VerylSymbolKind::GenericInstance(gi) = &sym.kind
            && let Some(base) = symbol_table::get_rc(gi.base)
        {
            sym = base;
        }
        let doc = (!sym.doc_comment.is_empty())
            .then(|| {
                Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: sym.doc_comment.format(false),
                })
            })
            .or_else(|| component_documentation(&sym));

        match &sym.kind {
            VerylSymbolKind::Module(m) => {
                if is_param_list {
                    let params: Vec<_> = m
                        .parameters
                        .iter()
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
                                .map(|e| format!(" = {}", stringify_expr(e)))
                                .unwrap_or_default();
                            (
                                p.name.to_string(),
                                format!(
                                    "{kw} {}: {}{val}",
                                    p.name,
                                    format_veryl_type(&prop.r#type)
                                ),
                            )
                        })
                        .collect();
                    return Some(build_signature_info(
                        &format!("{} #", sym.token.text),
                        &params,
                        "",
                        doc,
                        &ctx,
                    ));
                } else {
                    let ports: Vec<_> = m
                        .ports
                        .iter()
                        .map(|p| {
                            let prop = p.property();
                            let disp = if matches!(prop.direction, Direction::Interface) {
                                format!("{}: {}", p.name(), format_veryl_type(&prop.r#type))
                            } else {
                                format!(
                                    "{}: {} {}",
                                    p.name(),
                                    prop.direction,
                                    format_veryl_type(&prop.r#type)
                                )
                            };
                            (p.name().to_string(), disp)
                        })
                        .collect();
                    return Some(build_signature_info(
                        &sym.token.text.to_string(),
                        &ports,
                        "",
                        doc,
                        &ctx,
                    ));
                }
            }
            VerylSymbolKind::Interface(i) if is_param_list => {
                let params: Vec<_> = i
                    .parameters
                    .iter()
                    .map(|p| {
                        let prop = p.property();
                        (
                            p.name.to_string(),
                            format!("param {}: {}", p.name, format_veryl_type(&prop.r#type)),
                        )
                    })
                    .collect();
                return Some(build_signature_info(
                    &format!("{} #", sym.token.text),
                    &params,
                    "",
                    doc,
                    &ctx,
                ));
            }
            VerylSymbolKind::TbComponent(tb) => {
                if let TbComponentKind::External(key) = tb.kind
                    && let Some(manifest) = component_manifest_table::get(key)
                {
                    if is_param_list {
                        let params: Vec<_> = manifest
                            .params
                            .iter()
                            .map(|p| (p.name.clone(), format!("{}: {}", p.name, p.ty)))
                            .collect();
                        return Some(build_signature_info(
                            &format!("{} #", sym.token.text),
                            &params,
                            "",
                            doc,
                            &ctx,
                        ));
                    } else {
                        let mut ports: Vec<_> = manifest
                            .ports
                            .iter()
                            .map(|p| {
                                let ty = p.role.as_deref().unwrap_or(p.dir.as_str());
                                (p.name.clone(), format!("{}: {}", p.name, ty))
                            })
                            .collect();
                        for g in &manifest.groups {
                            ports.push((
                                g.name.clone(),
                                format!("{}: {}.{}", g.name, g.interface, g.modport),
                            ));
                        }
                        return Some(build_signature_info(
                            &sym.token.text.to_string(),
                            &ports,
                            "",
                            doc,
                            &ctx,
                        ));
                    }
                }
            }
            _ => {}
        }
    }

    // 2. Method call: `receiver.method(`
    let trimmed_before = before_paren.trim_end();
    if let Some(method_segs) = extract_scoped_ident_before(trimmed_before)
        && method_segs.len() == 1
    {
        let method_name = &method_segs[0];
        let before_method = trimmed_before
            .strip_suffix(method_name)
            .map(str::trim_end)
            .unwrap_or("");
        if let Some(before_dot) = before_method.strip_suffix('.') {
            let receiver_chain = extract_dot_receiver_chain(before_dot);
            if let Some(receiver) = resolve_member_chain(&receiver_chain, Some(&ns)) {
                if let VerylSymbolKind::TbComponent(tb) = &receiver.kind
                    && let TbComponentKind::External(key) = tb.kind
                    && let Some(manifest) = component_manifest_table::get(key)
                    && let Some(method) = manifest.methods.iter().find(|m| &m.name == method_name)
                {
                    let args: Vec<_> = method
                        .args
                        .iter()
                        .map(|a| (a.name.clone(), format!("{}: {}", a.name, a.ty)))
                        .collect();
                    let doc = method.doc.as_ref().map(|d| {
                        Documentation::MarkupContent(MarkupContent {
                            kind: MarkupKind::Markdown,
                            value: d.clone(),
                        })
                    });
                    return Some(build_signature_info(
                        &method.name,
                        &args,
                        &method.ret_suffix(),
                        doc,
                        &ctx,
                    ));
                }
                let mut method_ns = receiver.inner_namespace();
                let method_id = resource_table::insert_str(method_name);
                method_ns.paths.push(method_id);
                // Resolve `method_name` inside `receiver.inner_namespace()`.
                let inner = receiver.inner_namespace();
                if let Ok(resolved) =
                    symbol_table::resolve((&SymbolPath::new(&[method_id]), &inner))
                {
                    return signature_for_function(&resolved.found, &ctx);
                }
            }
        }
    }

    // 3. Direct / scoped function or system-function call
    let segs = extract_scoped_ident_before(trimmed_before)?;
    let parts: Vec<_> = segs.iter().map(|s| resource_table::insert_str(s)).collect();
    let path = SymbolPath::new(&parts);
    let resolved = symbol_table::resolve((&path, &ns)).ok()?;
    signature_for_function(&resolved.found, &ctx)
}

fn signature_for_function(symbol: &Symbol, ctx: &CallContext) -> Option<SignatureHelp> {
    let doc = (!symbol.doc_comment.is_empty()).then(|| {
        Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: symbol.doc_comment.format(false),
        })
    });
    match &symbol.kind {
        VerylSymbolKind::Function(f) => {
            let params: Vec<_> = f
                .ports
                .iter()
                .map(|p| {
                    let prop = p.property();
                    (
                        p.name().to_string(),
                        format!(
                            "{}: {} {}",
                            p.name(),
                            prop.direction,
                            format_veryl_type(&prop.r#type)
                        ),
                    )
                })
                .collect();
            let ret = f
                .ret
                .as_ref()
                .map(|r| format!(" -> {}", format_veryl_type(r)))
                .unwrap_or_default();
            Some(build_signature_info(
                &format!("function {}", symbol.token.text),
                &params,
                &ret,
                doc,
                ctx,
            ))
        }
        VerylSymbolKind::SystemFunction(sf) => {
            let params: Vec<_> = sf
                .ports
                .iter()
                .map(|p| {
                    let prop = p.property();
                    (
                        p.name().to_string(),
                        format!("{}: {}", p.name(), format_veryl_type(&prop.r#type)),
                    )
                })
                .collect();
            Some(build_signature_info(
                &symbol.token.text.to_string(),
                &params,
                "",
                doc,
                ctx,
            ))
        }
        _ => None,
    }
}
