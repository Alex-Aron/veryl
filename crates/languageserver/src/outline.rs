use crate::coordinates::{byte_range, position_to_byte};
use crate::semantic_tokens::is_keyword_token;
use ropey::Rope;
use similar::{ChangeTag, TextDiff};
use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use tower_lsp_server::ls_types::Uri as Url;
use tower_lsp_server::ls_types::{
    DocumentHighlight, DocumentHighlightKind, DocumentLink, DocumentSymbol, DocumentSymbolResponse,
    FoldingRange, FoldingRangeKind, Location, Position, Range, SelectionRange, SymbolInformation,
    SymbolKind, TextEdit,
};
use veryl_analyzer::symbol::Symbol;
use veryl_parser::ParolError;
use veryl_parser::resource_table::{PathId, TokenId};
use veryl_parser::token_range::TokenRange;
use veryl_parser::veryl_grammar_trait::*;
use veryl_parser::veryl_token::{Token, TokenSource, VerylToken};
use veryl_parser::veryl_walker::{Handler, HandlerPoint, VerylWalker};

struct HandlerRunner<'a>(&'a mut dyn Handler);

impl VerylWalker for HandlerRunner<'_> {
    fn get_handlers(&mut self) -> Option<Vec<&mut dyn Handler>> {
        Some(vec![self.0])
    }
}

pub(crate) fn walk_with_handler(handler: &mut dyn Handler, veryl: &Veryl) {
    HandlerRunner(handler).veryl(veryl);
}

fn token_range_to_lsp(rope: &Rope, tr: TokenRange) -> Range {
    let start = byte_range(rope, tr.beg.pos as usize, tr.beg.length as usize).start;
    let end = byte_range(rope, tr.end.pos as usize, tr.end.length as usize).end;
    if end < start {
        Range::new(start, start)
    } else {
        Range::new(start, end)
    }
}

fn cover_range(outer: Range, inner: Range) -> Range {
    Range::new(
        Position::new(
            outer.start.line.min(inner.start.line),
            if inner.start.line < outer.start.line {
                inner.start.character
            } else if inner.start.line == outer.start.line {
                outer.start.character.min(inner.start.character)
            } else {
                outer.start.character
            },
        ),
        Position::new(
            outer.end.line.max(inner.end.line),
            if inner.end.line > outer.end.line {
                inner.end.character
            } else if inner.end.line == outer.end.line {
                outer.end.character.max(inner.end.character)
            } else {
                outer.end.character
            },
        ),
    )
}

struct OutlineCollector<'a> {
    rope: &'a Rope,
    point: HandlerPoint,
    stack: Vec<Vec<DocumentSymbol>>,
    active: Vec<(String, Option<String>, SymbolKind, Range, Range)>,
}

impl<'a> OutlineCollector<'a> {
    fn new(rope: &'a Rope) -> Self {
        Self {
            rope,
            point: HandlerPoint::Before,
            stack: vec![Vec::new()],
            active: Vec::new(),
        }
    }

    fn make_symbol(
        &self,
        name: String,
        detail: Option<String>,
        kind: SymbolKind,
        full: TokenRange,
        sel: TokenRange,
        children: Option<Vec<DocumentSymbol>>,
    ) -> DocumentSymbol {
        let selection_range = token_range_to_lsp(self.rope, sel);
        let range = cover_range(token_range_to_lsp(self.rope, full), selection_range);
        #[allow(deprecated)]
        DocumentSymbol {
            name,
            detail,
            kind,
            tags: None,
            deprecated: None,
            range,
            selection_range,
            children,
        }
    }

    fn push_leaf(
        &mut self,
        name: String,
        detail: Option<String>,
        kind: SymbolKind,
        full: TokenRange,
        sel: TokenRange,
    ) {
        if let HandlerPoint::Before = self.point {
            let sym = self.make_symbol(name, detail, kind, full, sel, None);
            if let Some(top) = self.stack.last_mut() {
                top.push(sym);
            }
        }
    }

    fn handle_container(
        &mut self,
        name: String,
        detail: Option<String>,
        kind: SymbolKind,
        full: TokenRange,
        sel: TokenRange,
    ) {
        match self.point {
            HandlerPoint::Before => {
                let selection_range = token_range_to_lsp(self.rope, sel);
                let range = cover_range(token_range_to_lsp(self.rope, full), selection_range);
                self.active
                    .push((name, detail, kind, range, selection_range));
                self.stack.push(Vec::new());
            }
            HandlerPoint::After => {
                let children = self.stack.pop().unwrap_or_default();
                if let Some((name, detail, kind, range, selection_range)) = self.active.pop() {
                    #[allow(deprecated)]
                    let sym = DocumentSymbol {
                        name,
                        detail,
                        kind,
                        tags: None,
                        deprecated: None,
                        range,
                        selection_range,
                        children: Some(children),
                    };
                    if let Some(top) = self.stack.last_mut() {
                        top.push(sym);
                    }
                }
            }
        }
    }
}

impl Handler for OutlineCollector<'_> {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for OutlineCollector<'_> {
    fn module_declaration(&mut self, arg: &ModuleDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("module".to_string()),
            SymbolKind::MODULE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn proto_module_declaration(&mut self, arg: &ProtoModuleDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("proto module".to_string()),
            SymbolKind::MODULE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn interface_declaration(&mut self, arg: &InterfaceDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("interface".to_string()),
            SymbolKind::INTERFACE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn proto_interface_declaration(
        &mut self,
        arg: &ProtoInterfaceDeclaration,
    ) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("proto interface".to_string()),
            SymbolKind::INTERFACE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn package_declaration(&mut self, arg: &PackageDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("package".to_string()),
            SymbolKind::PACKAGE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn proto_package_declaration(
        &mut self,
        arg: &ProtoPackageDeclaration,
    ) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("proto package".to_string()),
            SymbolKind::PACKAGE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn alias_declaration(&mut self, arg: &AliasDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        let (kind, detail) = match arg.alias_declaration_group.as_ref() {
            AliasDeclarationGroup::Module(_) => (SymbolKind::MODULE, "alias module"),
            AliasDeclarationGroup::Interface(_) => (SymbolKind::INTERFACE, "alias interface"),
            AliasDeclarationGroup::Package(_) => (SymbolKind::PACKAGE, "alias package"),
        };
        self.push_leaf(
            name,
            Some(detail.to_string()),
            kind,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn function_declaration(&mut self, arg: &FunctionDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("function".to_string()),
            SymbolKind::FUNCTION,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn proto_function_declaration(
        &mut self,
        arg: &ProtoFunctionDeclaration,
    ) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("proto function".to_string()),
            SymbolKind::FUNCTION,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn struct_union_declaration(&mut self, arg: &StructUnionDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        let detail = match arg.struct_union.as_ref() {
            StructUnion::Struct(_) => "struct",
            StructUnion::Union(_) => "union",
        };
        self.handle_container(
            name,
            Some(detail.to_string()),
            SymbolKind::STRUCT,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn struct_union_item(&mut self, arg: &StructUnionItem) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            None,
            SymbolKind::FIELD,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn enum_declaration(&mut self, arg: &EnumDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("enum".to_string()),
            SymbolKind::ENUM,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn enum_item(&mut self, arg: &EnumItem) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            None,
            SymbolKind::ENUM_MEMBER,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn modport_declaration(&mut self, arg: &ModportDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.handle_container(
            name,
            Some("modport".to_string()),
            SymbolKind::INTERFACE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn modport_item(&mut self, arg: &ModportItem) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            None,
            SymbolKind::FIELD,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn type_def_declaration(&mut self, arg: &TypeDefDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("type".to_string()),
            SymbolKind::TYPE_PARAMETER,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn with_parameter_item(&mut self, arg: &WithParameterItem) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("param".to_string()),
            SymbolKind::CONSTANT,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn with_generic_parameter_item(
        &mut self,
        arg: &WithGenericParameterItem,
    ) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("generic".to_string()),
            SymbolKind::TYPE_PARAMETER,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn port_declaration_item(&mut self, arg: &PortDeclarationItem) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("port".to_string()),
            SymbolKind::PROPERTY,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn let_declaration(&mut self, arg: &LetDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("let".to_string()),
            SymbolKind::VARIABLE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn let_statement(&mut self, arg: &LetStatement) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("let".to_string()),
            SymbolKind::VARIABLE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn var_declaration(&mut self, arg: &VarDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("var".to_string()),
            SymbolKind::VARIABLE,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn const_declaration(&mut self, arg: &ConstDeclaration) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        self.push_leaf(
            name,
            Some("const".to_string()),
            SymbolKind::CONSTANT,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn component_instantiation(&mut self, arg: &ComponentInstantiation) -> Result<(), ParolError> {
        let name = arg.identifier.identifier_token.to_string();
        let target = arg.scoped_identifier.identifier().token.text.to_string();
        self.push_leaf(
            name,
            Some(format!("inst {target}")),
            SymbolKind::OBJECT,
            arg.into(),
            arg.identifier.as_ref().into(),
        );
        Ok(())
    }

    fn generate_for_declaration(&mut self, arg: &GenerateForDeclaration) -> Result<(), ParolError> {
        let label = arg
            .generate_named_block
            .identifier
            .identifier_token
            .to_string();
        let sel: TokenRange = arg.generate_named_block.identifier.as_ref().into();
        self.handle_container(
            label,
            Some("for".to_string()),
            SymbolKind::NAMESPACE,
            arg.into(),
            sel,
        );
        Ok(())
    }
}

fn flatten_symbols(
    symbols: &[DocumentSymbol],
    uri: &Url,
    container_name: Option<&str>,
    out: &mut Vec<SymbolInformation>,
) {
    for sym in symbols {
        #[allow(deprecated)]
        out.push(SymbolInformation {
            name: sym.name.clone(),
            kind: sym.kind,
            tags: sym.tags.clone(),
            deprecated: None,
            location: Location {
                uri: uri.clone(),
                range: sym.selection_range,
            },
            container_name: container_name.map(str::to_string),
        });
        if let Some(children) = &sym.children {
            flatten_symbols(children, uri, Some(&sym.name), out);
        }
    }
}

pub(crate) fn document_symbols(
    rope: &Rope,
    veryl: &Veryl,
    hierarchical: bool,
    uri: &Url,
) -> DocumentSymbolResponse {
    let mut collector = OutlineCollector::new(rope);
    walk_with_handler(&mut collector, veryl);
    let root = collector.stack.pop().unwrap_or_default();
    if hierarchical {
        DocumentSymbolResponse::Nested(root)
    } else {
        let mut flat = Vec::new();
        flatten_symbols(&root, uri, None, &mut flat);
        DocumentSymbolResponse::Flat(flat)
    }
}

struct WriteSiteCollector {
    point: HandlerPoint,
    writes: HashSet<TokenId>,
}

impl WriteSiteCollector {
    fn new() -> Self {
        Self {
            point: HandlerPoint::Before,
            writes: HashSet::new(),
        }
    }

    fn mark_hierarchical_write(&mut self, id: &HierarchicalIdentifier) {
        self.writes.insert(id.identifier.identifier_token.token.id);
        if let Some(last) = id.hierarchical_identifier_list0.last() {
            self.writes
                .insert(last.identifier.identifier_token.token.id);
        }
    }

    fn mark_expression_write(&mut self, id: &ExpressionIdentifier) {
        self.writes
            .insert(id.scoped_identifier.identifier().token.id);
        if let Some(last) = id.expression_identifier_list0.last() {
            self.writes
                .insert(last.identifier.identifier_token.token.id);
        }
    }
}

impl Handler for WriteSiteCollector {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for WriteSiteCollector {
    fn assign_declaration(&mut self, arg: &AssignDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let dests: Vec<&HierarchicalIdentifier> = arg.assign_destination.as_ref().into();
            for dest in dests {
                self.mark_hierarchical_write(dest);
            }
        }
        Ok(())
    }

    fn identifier_statement(&mut self, arg: &IdentifierStatement) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point
            && matches!(
                arg.identifier_statement_group.as_ref(),
                IdentifierStatementGroup::Assignment(_)
            )
        {
            self.mark_expression_write(&arg.expression_identifier);
        }
        Ok(())
    }

    fn concatenation_assignment(
        &mut self,
        arg: &ConcatenationAssignment,
    ) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let dests: Vec<&AssignConcatenationItem> =
                arg.assign_concatenation_list.as_ref().into();
            for dest in dests {
                self.mark_hierarchical_write(&dest.hierarchical_identifier);
            }
        }
        Ok(())
    }

    fn let_declaration(&mut self, arg: &LetDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            self.writes.insert(arg.identifier.identifier_token.token.id);
        }
        Ok(())
    }

    fn let_statement(&mut self, arg: &LetStatement) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            self.writes.insert(arg.identifier.identifier_token.token.id);
        }
        Ok(())
    }

    fn const_declaration(&mut self, arg: &ConstDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            self.writes.insert(arg.identifier.identifier_token.token.id);
        }
        Ok(())
    }
}

pub(crate) fn document_highlights(
    rope: &Rope,
    path_id: PathId,
    veryl: &Veryl,
    symbol: &Symbol,
    references: Option<&[Token]>,
) -> Vec<DocumentHighlight> {
    let mut collector = WriteSiteCollector::new();
    walk_with_handler(&mut collector, veryl);

    let mut tokens = Vec::new();
    if matches!(symbol.token.source, TokenSource::File { path, .. } if path == path_id)
        && symbol.token.length > 0
    {
        tokens.push(symbol.token);
    }
    if let Some(refs) = references {
        for &tok in refs {
            if matches!(tok.source, TokenSource::File { path, .. } if path == path_id)
                && tok.length > 0
                && !is_keyword_token(tok)
            {
                tokens.push(tok);
            }
        }
    }
    tokens.sort_unstable_by_key(|t| (t.pos, t.length));
    tokens.dedup_by_key(|t| (t.pos, t.length));

    tokens
        .into_iter()
        .map(|tok| {
            let range = byte_range(rope, tok.pos as usize, tok.length as usize);
            let kind = if collector.writes.contains(&tok.id) {
                DocumentHighlightKind::WRITE
            } else {
                DocumentHighlightKind::READ
            };
            DocumentHighlight {
                range,
                kind: Some(kind),
            }
        })
        .collect()
}

struct FoldingCollector<'a> {
    rope: &'a Rope,
    point: HandlerPoint,
    ranges: Vec<FoldingRange>,
}

impl<'a> FoldingCollector<'a> {
    fn new(rope: &'a Rope) -> Self {
        Self {
            rope,
            point: HandlerPoint::Before,
            ranges: Vec::new(),
        }
    }

    fn push_region(&mut self, tr: TokenRange, kind: FoldingRangeKind) {
        if let HandlerPoint::Before = self.point {
            let range = token_range_to_lsp(self.rope, tr);
            if range.end.line > range.start.line {
                self.ranges.push(FoldingRange {
                    start_line: range.start.line,
                    start_character: Some(range.start.character),
                    end_line: range.end.line,
                    end_character: Some(range.end.character),
                    kind: Some(kind),
                    collapsed_text: None,
                });
            }
        }
    }
}

impl Handler for FoldingCollector<'_> {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for FoldingCollector<'_> {
    fn module_declaration(&mut self, arg: &ModuleDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn interface_declaration(&mut self, arg: &InterfaceDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn proto_interface_declaration(
        &mut self,
        arg: &ProtoInterfaceDeclaration,
    ) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn package_declaration(&mut self, arg: &PackageDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn proto_package_declaration(
        &mut self,
        arg: &ProtoPackageDeclaration,
    ) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn function_declaration(&mut self, arg: &FunctionDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn struct_union_declaration(&mut self, arg: &StructUnionDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn enum_declaration(&mut self, arg: &EnumDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn modport_declaration(&mut self, arg: &ModportDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn statement_block(&mut self, arg: &StatementBlock) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn generate_named_block(&mut self, arg: &GenerateNamedBlock) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn always_ff_declaration(&mut self, arg: &AlwaysFfDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn always_comb_declaration(&mut self, arg: &AlwaysCombDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn initial_declaration(&mut self, arg: &InitialDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn final_declaration(&mut self, arg: &FinalDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
    fn embed_declaration(&mut self, arg: &EmbedDeclaration) -> Result<(), ParolError> {
        self.push_region(arg.into(), FoldingRangeKind::Region);
        Ok(())
    }
}

pub(crate) fn folding_ranges(rope: &Rope, veryl: Option<&Veryl>) -> Vec<FoldingRange> {
    let mut ranges = Vec::new();
    if let Some(veryl) = veryl {
        let mut collector = FoldingCollector::new(rope);
        walk_with_handler(&mut collector, veryl);
        ranges.extend(collector.ranges);
    }

    // Add contiguous line-comment, block-comment, and import-group folds directly from text.
    let mut import_start: Option<u32> = None;
    let mut line_comment_start: Option<u32> = None;
    let mut block_comment_start: Option<u32> = None;

    for (idx, line) in rope.lines().enumerate() {
        let line_no = idx as u32;
        let trimmed = line.as_str().map(str::trim).unwrap_or_default();

        if block_comment_start.is_none() && trimmed.starts_with("import ") {
            if import_start.is_none() {
                import_start = Some(line_no);
            }
        } else if let Some(start) = import_start.take()
            && line_no > start + 1
        {
            ranges.push(FoldingRange {
                start_line: start,
                start_character: None,
                end_line: line_no - 1,
                end_character: None,
                kind: Some(FoldingRangeKind::Imports),
                collapsed_text: None,
            });
        }

        if block_comment_start.is_none() && trimmed.starts_with("//") {
            if line_comment_start.is_none() {
                line_comment_start = Some(line_no);
            }
        } else if let Some(start) = line_comment_start.take()
            && line_no > start + 1
        {
            ranges.push(FoldingRange {
                start_line: start,
                start_character: None,
                end_line: line_no - 1,
                end_character: None,
                kind: Some(FoldingRangeKind::Comment),
                collapsed_text: None,
            });
        }

        let text_owned;
        let line_str = match line.as_str() {
            Some(s) => s,
            None => {
                text_owned = line.to_string();
                &text_owned
            }
        };
        if block_comment_start.is_none()
            && let Some(open) = line_str.find("/*")
            && !line_str[open + 2..].contains("*/")
        {
            block_comment_start = Some(line_no);
        } else if let Some(start) = block_comment_start
            && line_str.contains("*/")
        {
            block_comment_start = None;
            if line_no > start {
                ranges.push(FoldingRange {
                    start_line: start,
                    start_character: None,
                    end_line: line_no,
                    end_character: None,
                    kind: Some(FoldingRangeKind::Comment),
                    collapsed_text: None,
                });
            }
        }
    }

    let last_line = rope.len_lines().saturating_sub(1) as u32;
    if let Some(start) = import_start
        && last_line > start
    {
        ranges.push(FoldingRange {
            start_line: start,
            start_character: None,
            end_line: last_line,
            end_character: None,
            kind: Some(FoldingRangeKind::Imports),
            collapsed_text: None,
        });
    }
    if let Some(start) = line_comment_start
        && last_line > start
    {
        ranges.push(FoldingRange {
            start_line: start,
            start_character: None,
            end_line: last_line,
            end_character: None,
            kind: Some(FoldingRangeKind::Comment),
            collapsed_text: None,
        });
    }

    let mut seen = BTreeSet::new();
    ranges.retain(|r| seen.insert((r.start_line, r.end_line)));
    ranges.sort_by_key(|r| (r.start_line, r.end_line));
    ranges
}

struct SelectionCollector {
    offset: usize,
    point: HandlerPoint,
    spans: Vec<(usize, usize)>,
}

impl SelectionCollector {
    fn new(offset: usize) -> Self {
        Self {
            offset,
            point: HandlerPoint::Before,
            spans: Vec::new(),
        }
    }

    fn record_range(&mut self, tr: TokenRange) {
        if let HandlerPoint::Before = self.point {
            let beg = tr.beg.pos as usize;
            let end = tr.end.pos as usize + tr.end.length as usize;
            if beg <= self.offset && self.offset <= end && end > beg {
                self.spans.push((beg, end));
            }
        }
    }
}

impl Handler for SelectionCollector {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for SelectionCollector {
    fn identifier(&mut self, arg: &Identifier) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn expression_identifier(&mut self, arg: &ExpressionIdentifier) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn scoped_identifier(&mut self, arg: &ScopedIdentifier) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn hierarchical_identifier(&mut self, arg: &HierarchicalIdentifier) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn factor(&mut self, arg: &Factor) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn expression(&mut self, arg: &Expression) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn statement(&mut self, arg: &Statement) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn statement_block(&mut self, arg: &StatementBlock) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn let_statement(&mut self, arg: &LetStatement) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn let_declaration(&mut self, arg: &LetDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn var_declaration(&mut self, arg: &VarDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn const_declaration(&mut self, arg: &ConstDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn assign_declaration(&mut self, arg: &AssignDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn component_instantiation(&mut self, arg: &ComponentInstantiation) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn inst_declaration(&mut self, arg: &InstDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn port_declaration_item(&mut self, arg: &PortDeclarationItem) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn port_declaration(&mut self, arg: &PortDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn with_parameter_item(&mut self, arg: &WithParameterItem) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn with_parameter(&mut self, arg: &WithParameter) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn always_ff_declaration(&mut self, arg: &AlwaysFfDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn always_comb_declaration(&mut self, arg: &AlwaysCombDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn function_declaration(&mut self, arg: &FunctionDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn struct_union_declaration(&mut self, arg: &StructUnionDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn enum_declaration(&mut self, arg: &EnumDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn modport_declaration(&mut self, arg: &ModportDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn module_declaration(&mut self, arg: &ModuleDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn interface_declaration(&mut self, arg: &InterfaceDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
    fn package_declaration(&mut self, arg: &PackageDeclaration) -> Result<(), ParolError> {
        self.record_range(arg.into());
        Ok(())
    }
}

struct SelectionRunner<'a>(&'a mut SelectionCollector);

impl VerylWalker for SelectionRunner<'_> {
    fn veryl_token(&mut self, arg: &VerylToken) {
        let beg = arg.token.pos as usize;
        let end = beg + arg.token.length as usize;
        if beg <= self.0.offset && self.0.offset <= end && end > beg {
            self.0.spans.push((beg, end));
        }
    }

    fn get_handlers(&mut self) -> Option<Vec<&mut dyn Handler>> {
        Some(vec![self.0])
    }
}

pub(crate) fn selection_ranges(
    rope: &Rope,
    veryl: &Veryl,
    positions: &[Position],
) -> Vec<SelectionRange> {
    let full_doc = byte_range(rope, 0, rope.len_bytes());
    positions
        .iter()
        .map(|&pos| {
            let offset = position_to_byte(rope, pos);
            let mut collector = SelectionCollector::new(offset);
            SelectionRunner(&mut collector).veryl(veryl);

            let mut ranges: Vec<Range> = collector
                .spans
                .into_iter()
                .map(|(beg, end)| byte_range(rope, beg, end - beg))
                .collect();
            ranges.push(full_doc);
            ranges.sort_by_key(|r| {
                (
                    r.end.line.saturating_sub(r.start.line),
                    if r.end.line == r.start.line {
                        r.end.character.saturating_sub(r.start.character)
                    } else {
                        u32::MAX
                    },
                )
            });
            ranges.dedup();

            // Build linked chain from outermost down to innermost.
            let mut current: Option<SelectionRange> = None;
            for r in ranges.into_iter().rev() {
                current = Some(SelectionRange {
                    range: r,
                    parent: current.map(Box::new),
                });
            }
            current.unwrap_or(SelectionRange {
                range: full_doc,
                parent: None,
            })
        })
        .collect()
}

struct IncludeLinkCollector<'a> {
    rope: &'a Rope,
    doc_dir: &'a Path,
    point: HandlerPoint,
    links: Vec<DocumentLink>,
}

impl Handler for IncludeLinkCollector<'_> {
    fn set_point(&mut self, p: HandlerPoint) {
        self.point = p;
    }
}

impl VerylGrammarTrait for IncludeLinkCollector<'_> {
    fn include_declaration(&mut self, arg: &IncludeDeclaration) -> Result<(), ParolError> {
        if let HandlerPoint::Before = self.point {
            let tok = arg.string_literal.string_literal_token.token;
            let raw = tok.text.to_string();
            if let Some(rel) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                let target_path = self.doc_dir.join(rel);
                let resolved = target_path.canonicalize().unwrap_or(target_path);
                if let Some(uri) = Url::from_file_path(&resolved) {
                    let range = byte_range(self.rope, tok.pos as usize, tok.length as usize);
                    self.links.push(DocumentLink {
                        range,
                        target: Some(uri),
                        tooltip: Some(resolved.to_string_lossy().to_string()),
                        data: None,
                    });
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn document_links(
    rope: &Rope,
    doc_path: &Path,
    veryl: Option<&Veryl>,
) -> Vec<DocumentLink> {
    let mut links = Vec::new();
    if let (Some(veryl), Some(doc_dir)) = (veryl, doc_path.parent()) {
        let mut collector = IncludeLinkCollector {
            rope,
            doc_dir,
            point: HandlerPoint::Before,
            links: Vec::new(),
        };
        walk_with_handler(&mut collector, veryl);
        links.extend(collector.links);
    }

    for (line_idx, line_slice) in rope.lines().enumerate() {
        let line_owned;
        let line = match line_slice.as_str() {
            Some(s) => s,
            None => {
                line_owned = line_slice.to_string();
                &line_owned
            }
        };
        let mut search_from = 0usize;
        while let Some(rel) = line[search_from..].find("http") {
            let start = search_from + rel;
            let rest = &line[start..];
            if !(rest.starts_with("https://") || rest.starts_with("http://")) {
                search_from = start + 4;
                continue;
            }
            let end_rel = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`'))
                .unwrap_or(rest.len());
            let mut url_str = &rest[..end_rel];
            url_str = url_str.trim_end_matches(['.', ',', ';', ')', ']']);
            if let Ok(target) = url_str.parse::<Url>() {
                let line_byte_start = rope.line_to_byte(line_idx);
                let range = byte_range(rope, line_byte_start + start, url_str.len());
                links.push(DocumentLink {
                    range,
                    target: Some(target),
                    tooltip: None,
                    data: None,
                });
            }
            search_from = start + end_rel.max(4);
        }
    }

    links
}

pub(crate) fn range_formatting_edits(
    raw_input: &str,
    formatted: &str,
    requested: Range,
) -> Vec<TextEdit> {
    let diff = TextDiff::from_lines(raw_input, formatted);
    let mut edits = Vec::new();
    let old_rope = Rope::from_str(raw_input);
    let old_line_count = old_rope.len_lines() as u32;

    let pos_at_line_start = |line: u32| -> Position {
        if line < old_line_count {
            Position::new(line, 0)
        } else {
            byte_range(&old_rope, raw_input.len(), 0).end
        }
    };

    for op in diff.ops() {
        let old_range = op.old_range();
        if matches!(op.tag(), similar::DiffTag::Equal) {
            continue;
        }
        let start_line = old_range.start as u32;
        let end_line = old_range.end as u32;
        let intersects = if start_line == end_line {
            start_line >= requested.start.line && start_line <= requested.end.line
        } else {
            end_line > requested.start.line && start_line <= requested.end.line
        };
        if !intersects {
            continue;
        }
        let mut new_text = String::new();
        for change in diff.iter_changes(op) {
            if matches!(change.tag(), ChangeTag::Insert | ChangeTag::Equal) {
                new_text.push_str(change.value());
            }
        }
        edits.push(TextEdit {
            range: Range::new(pos_at_line_start(start_line), pos_at_line_start(end_line)),
            new_text,
        });
    }

    edits
}
