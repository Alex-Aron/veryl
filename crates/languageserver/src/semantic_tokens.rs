use crate::coordinates::byte_range;
use crate::keyword::KEYWORDS;
use ropey::Rope;
use std::cmp::Reverse;
use std::collections::HashMap;
use tower_lsp_server::ls_types::{
    Position, Range, SemanticToken, SemanticTokenModifier, SemanticTokenType,
};
use veryl_analyzer::symbol::SymbolKind as VerylSymbolKind;
use veryl_analyzer::symbol::{GenericBoundKind, SymbolId, TypeKind};
use veryl_analyzer::symbol_table;
use veryl_parser::resource_table::PathId;
use veryl_parser::veryl_grammar_trait::{
    AlwaysCombDeclaration, AlwaysFfDeclaration, AssignDeclaration, ComponentInstantiation,
    ConstDeclaration, EnumDeclaration, FunctionDeclaration, GenDeclaration, ImportDeclaration,
    InstParameterItem, InstPortItem, LetDeclaration, ModportDeclaration, PackageDeclaration,
    PortDeclaration, StatementBlock, StructUnionDeclaration, TypeDefDeclaration, VarDeclaration,
    Veryl, WithGenericParameter, WithParameter,
};
use veryl_parser::veryl_token::{Token, TokenSource};
use veryl_parser::veryl_walker::VerylWalker;

pub(crate) fn is_keyword_token(token: Token) -> bool {
    let token_text = token.text.to_string();
    KEYWORDS.contains(&token_text.as_str())
}

fn semantic_kind(kind: &VerylSymbolKind) -> Option<(semantic_legend::TokenType, u32)> {
    use semantic_legend::{DEFAULT_LIBRARY, READONLY, TokenType};

    Some(match kind {
        VerylSymbolKind::Package(_) | VerylSymbolKind::AliasPackage(_) => (TokenType::Namespace, 0),
        VerylSymbolKind::Interface(_)
        | VerylSymbolKind::AliasInterface(_)
        | VerylSymbolKind::Modport(_) => (TokenType::Interface, 0),
        VerylSymbolKind::GenericParameter(_) => (TokenType::TypeParameter, 0),
        VerylSymbolKind::Port(_)
        | VerylSymbolKind::StructMember(_)
        | VerylSymbolKind::UnionMember(_)
        | VerylSymbolKind::ModportVariableMember(_) => (TokenType::Property, 0),
        VerylSymbolKind::Function(_) | VerylSymbolKind::ModportFunctionMember(_) => {
            (TokenType::Function, 0)
        }
        VerylSymbolKind::SystemFunction(_) => (TokenType::Function, DEFAULT_LIBRARY),
        VerylSymbolKind::Struct(_) => (TokenType::Struct, 0),
        VerylSymbolKind::Union(_)
        | VerylSymbolKind::TypeDef(_)
        | VerylSymbolKind::Module(_)
        | VerylSymbolKind::AliasModule(_)
        | VerylSymbolKind::TbComponent(_)
        | VerylSymbolKind::SystemVerilog => (TokenType::Type, 0),
        VerylSymbolKind::Enum(_) => (TokenType::Enum, 0),
        VerylSymbolKind::EnumMember(_) => (TokenType::EnumMember, 0),
        VerylSymbolKind::Variable(_) | VerylSymbolKind::Genvar => (TokenType::Variable, 0),
        VerylSymbolKind::Parameter(parameter)
            if matches!(parameter.r#type.kind, TypeKind::Type) =>
        {
            (TokenType::Type, 0)
        }
        VerylSymbolKind::GenericConst(constant)
            if matches!(constant.bound, GenericBoundKind::Proto(_)) =>
        {
            (TokenType::Variable, READONLY)
        }
        VerylSymbolKind::GenericConst(_) => (TokenType::Type, 0),
        VerylSymbolKind::Parameter(_) => (TokenType::Variable, READONLY),
        _ => return None,
    })
}

struct InstantiationTokens<'a>(&'a mut Vec<(Token, semantic_legend::TokenType, u32)>);

impl VerylWalker for InstantiationTokens<'_> {
    fn component_instantiation(&mut self, arg: &ComponentInstantiation) {
        let name = &arg.scoped_identifier;
        let token = name.scoped_identifier_list.last().map_or_else(
            || name.identifier(),
            |item| &item.identifier.identifier_token,
        );
        self.0
            .push((token.token, semantic_legend::TokenType::Type, 0));
        if let Some(parameters) = &arg.component_instantiation_opt1 {
            self.inst_parameter(&parameters.inst_parameter);
        }
        if let Some(ports) = &arg.component_instantiation_opt2 {
            self.inst_port(&ports.inst_port);
        }
    }

    fn inst_parameter_item(&mut self, arg: &InstParameterItem) {
        if arg.inst_parameter_item_opt.is_some() {
            self.0.push((
                arg.identifier.identifier_token.token,
                semantic_legend::TokenType::Parameter,
                0,
            ));
        }
    }

    fn inst_port_item(&mut self, arg: &InstPortItem) {
        if arg.inst_port_item_opt.is_some() {
            self.0.push((
                arg.identifier.identifier_token.token,
                semantic_legend::TokenType::Parameter,
                0,
            ));
        }
    }

    // Only descriptions, generate items, and unsafe blocks can contain instantiations.
    fn statement_block(&mut self, _: &StatementBlock) {}
    fn function_declaration(&mut self, _: &FunctionDeclaration) {}
    fn package_declaration(&mut self, _: &PackageDeclaration) {}
    fn struct_union_declaration(&mut self, _: &StructUnionDeclaration) {}
    fn enum_declaration(&mut self, _: &EnumDeclaration) {}
    fn always_ff_declaration(&mut self, _: &AlwaysFfDeclaration) {}
    fn always_comb_declaration(&mut self, _: &AlwaysCombDeclaration) {}
    fn assign_declaration(&mut self, _: &AssignDeclaration) {}
    fn let_declaration(&mut self, _: &LetDeclaration) {}
    fn var_declaration(&mut self, _: &VarDeclaration) {}
    fn const_declaration(&mut self, _: &ConstDeclaration) {}
    fn gen_declaration(&mut self, _: &GenDeclaration) {}
    fn type_def_declaration(&mut self, _: &TypeDefDeclaration) {}
    fn modport_declaration(&mut self, _: &ModportDeclaration) {}
    fn import_declaration(&mut self, _: &ImportDeclaration) {}
    fn with_parameter(&mut self, _: &WithParameter) {}
    fn with_generic_parameter(&mut self, _: &WithGenericParameter) {}
    fn port_declaration(&mut self, _: &PortDeclaration) {}
}

type RawToken = (Token, semantic_legend::TokenType, u32);

fn collect_raw_tokens(
    path: PathId,
    refreshed_references: Option<&[(SymbolId, Token)]>,
    syntax: Option<&Veryl>,
) -> Vec<RawToken> {
    use semantic_legend::{DECLARATION, TokenType};

    let in_document = |token: Token| {
        matches!(token.source, TokenSource::File { path: source, .. } if source == path)
            && token.length != 0
    };
    let mut tokens = Vec::new();
    symbol_table::for_each_symbol_with_references(|symbol, references| {
        let Some((kind, modifiers)) = semantic_kind(&symbol.kind) else {
            return;
        };
        // Module declaration names retain their TextMate scope.
        if in_document(symbol.token)
            && !matches!(
                symbol.kind,
                VerylSymbolKind::Module(_)
                    | VerylSymbolKind::AliasModule(_)
                    | VerylSymbolKind::TbComponent(_)
                    | VerylSymbolKind::SystemVerilog
            )
        {
            tokens.push((symbol.token, kind, modifiers | DECLARATION));
        }
        if refreshed_references.is_none() {
            for &reference in references {
                if in_document(reference) && !is_keyword_token(reference) {
                    tokens.push((reference, kind, modifiers));
                }
            }
        }
    });
    for &(id, reference) in refreshed_references.unwrap_or_default() {
        if in_document(reference)
            && !is_keyword_token(reference)
            && let Some(symbol) = symbol_table::get_shared(id)
            && let Some((kind, modifiers)) = semantic_kind(&symbol.kind)
        {
            tokens.push((reference, kind, modifiers));
        }
    }
    if let Some(syntax) = syntax {
        InstantiationTokens(&mut tokens).veryl(syntax);
    }

    // Resolution can record the same span more than once. LSP tokens must not overlap.
    tokens.sort_unstable_by_key(|(token, kind, modifiers)| {
        (
            token.pos,
            Reverse(token.length),
            modifiers & DECLARATION == 0,
            // Prefer a resolved interface over the syntactic Type fallback.
            *kind == TokenType::Type,
            *kind,
        )
    });
    tokens
}

#[derive(Clone, Copy)]
struct CursorPos {
    offset: usize,
    line: u32,
    column: u32,
}

struct SourceCursor {
    text: String,
    pos: CursorPos,
}

impl SourceCursor {
    fn new(text: String) -> Self {
        Self {
            text,
            pos: CursorPos {
                offset: 0,
                line: 0,
                column: 0,
            },
        }
    }

    /// Advances `pos` monotonically to `target`, matching `crate::coordinates::byte_position`
    /// on ASCII, UTF-8 (including astral code points), CRLF, CR, and Unicode line breaks.
    fn advance_pos(text: &str, pos: &mut CursorPos, target: usize) -> Position {
        let mut target = target.min(text.len());
        while target > pos.offset && !text.is_char_boundary(target) {
            target -= 1;
        }

        let bytes = text.as_bytes();
        while pos.offset < target {
            let b = bytes[pos.offset];
            if b < 0x80 && !matches!(b, b'\n' | b'\r' | 0x0B | 0x0C) {
                let start = pos.offset;
                pos.offset += 1;
                while pos.offset < target {
                    let b = bytes[pos.offset];
                    if b >= 0x80 || matches!(b, b'\n' | b'\r' | 0x0B | 0x0C) {
                        break;
                    }
                    pos.offset += 1;
                }
                pos.column += (pos.offset - start) as u32;
                continue;
            }
            if b == b'\r' {
                if bytes.get(pos.offset + 1) == Some(&b'\n') {
                    if pos.offset + 1 < target {
                        pos.offset += 2;
                        pos.line += 1;
                        pos.column = 0;
                    } else {
                        // Stopping between `\r` and `\n` stays on the current line and
                        // excludes `\r` from the column count, matching `byte_position`.
                        pos.offset += 1;
                    }
                } else {
                    pos.offset += 1;
                    pos.line += 1;
                    pos.column = 0;
                }
                continue;
            }
            let ch = text[pos.offset..].chars().next().unwrap();
            pos.offset += ch.len_utf8();
            if matches!(
                ch,
                '\n' | '\x0B' | '\x0C' | '\u{0085}' | '\u{2028}' | '\u{2029}'
            ) {
                pos.line += 1;
                pos.column = 0;
            } else {
                pos.column += ch.len_utf16() as u32;
            }
        }
        Position::new(pos.line, pos.column)
    }
}

fn push_semantic_token(
    data: &mut Vec<SemanticToken>,
    previous: &mut Position,
    start: Position,
    end: Position,
    kind: semantic_legend::TokenType,
    modifiers: u32,
) {
    let delta_line = start.line - previous.line;
    data.push(SemanticToken {
        delta_line,
        delta_start: if delta_line == 0 {
            start.character - previous.character
        } else {
            start.character
        },
        length: end.character - start.character,
        token_type: kind as u32,
        token_modifiers_bitset: modifiers,
    });
    *previous = start;
}

fn encode_with_cursor_in_range(tokens: Vec<RawToken>, filter: Option<Range>) -> Vec<SemanticToken> {
    let mut data = Vec::with_capacity(tokens.len());
    let mut sources: HashMap<TokenSource, SourceCursor> = HashMap::new();
    let mut previous = Position::default();
    let mut previous_end = 0;

    for (token, kind, modifiers) in tokens {
        if token.pos < previous_end {
            continue;
        }
        let Some(end) = token.pos.checked_add(token.length) else {
            continue;
        };
        let cursor = sources
            .entry(token.source)
            .or_insert_with(|| SourceCursor::new(token.source.get_text()));
        if end as usize > cursor.text.len() {
            continue;
        }

        let mut end_pos = cursor.pos;
        let start = SourceCursor::advance_pos(&cursor.text, &mut end_pos, token.pos as usize);
        let end_position = SourceCursor::advance_pos(&cursor.text, &mut end_pos, end as usize);
        if start.line != end_position.line || start.character >= end_position.character {
            continue;
        }
        cursor.pos = end_pos;
        previous_end = end;

        if let Some(range) = filter {
            if start >= range.end {
                break;
            }
            if end_position <= range.start {
                continue;
            }
        }

        push_semantic_token(
            &mut data,
            &mut previous,
            start,
            end_position,
            kind,
            modifiers,
        );
    }
    data
}

fn encode_with_cursor(tokens: Vec<RawToken>) -> Vec<SemanticToken> {
    encode_with_cursor_in_range(tokens, None)
}

fn encode_with_rope(tokens: Vec<RawToken>) -> Vec<SemanticToken> {
    let mut data = Vec::new();
    let mut sources = HashMap::new();
    let mut previous = Position::default();
    let mut previous_end = 0;
    for (token, kind, modifiers) in tokens {
        if token.pos < previous_end {
            continue;
        }
        let text = sources
            .entry(token.source)
            .or_insert_with(|| Rope::from_str(&token.source.get_text()));
        let Some(end) = token.pos.checked_add(token.length) else {
            continue;
        };
        if end as usize > text.len_bytes() {
            continue;
        }
        let range = byte_range(text, token.pos as usize, token.length as usize);
        let start = range.start;
        if start.line != range.end.line || start.character >= range.end.character {
            continue;
        }

        push_semantic_token(&mut data, &mut previous, start, range.end, kind, modifiers);
        previous_end = end;
    }
    data
}

/// Collects LSP semantic tokens for `path` using the single-pass `SourceCursor`.
pub fn collect_semantic_tokens(
    path: PathId,
    refreshed_references: Option<&[(SymbolId, Token)]>,
    syntax: Option<&Veryl>,
) -> Vec<SemanticToken> {
    let tokens = collect_raw_tokens(path, refreshed_references, syntax);
    encode_with_cursor(tokens)
}

/// Collects LSP semantic tokens intersecting `range` for `path`.
pub fn collect_semantic_tokens_range(
    path: PathId,
    refreshed_references: Option<&[(SymbolId, Token)]>,
    syntax: Option<&Veryl>,
    range: Range,
) -> Vec<SemanticToken> {
    let tokens = collect_raw_tokens(path, refreshed_references, syntax);
    encode_with_cursor_in_range(tokens, Some(range))
}

/// Reference baseline encoder backed by `Rope` + `byte_position` for parity tests and benchmarks.
#[doc(hidden)]
pub fn collect_semantic_tokens_with_rope(
    path: PathId,
    refreshed_references: Option<&[(SymbolId, Token)]>,
    syntax: Option<&Veryl>,
) -> Vec<SemanticToken> {
    let tokens = collect_raw_tokens(path, refreshed_references, syntax);
    encode_with_rope(tokens)
}

pub mod semantic_legend {
    use super::*;

    #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
    pub enum TokenType {
        Property,
        Function,
        Struct,
        Type,
        Enum,
        EnumMember,
        Variable,
        Parameter,
        Namespace,
        Interface,
        TypeParameter,
    }

    pub const DECLARATION: u32 = 1 << 0;
    pub const READONLY: u32 = 1 << 1;
    pub const DEFAULT_LIBRARY: u32 = 1 << 2;

    pub fn get_token_types() -> Vec<SemanticTokenType> {
        vec![
            SemanticTokenType::PROPERTY,
            SemanticTokenType::FUNCTION,
            SemanticTokenType::STRUCT,
            SemanticTokenType::TYPE,
            SemanticTokenType::ENUM,
            SemanticTokenType::ENUM_MEMBER,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::INTERFACE,
            SemanticTokenType::TYPE_PARAMETER,
        ]
    }

    pub fn get_token_modifiers() -> Vec<SemanticTokenModifier> {
        vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::READONLY,
            SemanticTokenModifier::DEFAULT_LIBRARY,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinates::byte_position;
    use std::path::PathBuf;
    use veryl_analyzer::Analyzer;
    use veryl_metadata::Metadata;
    use veryl_parser::Parser;
    use veryl_parser::resource_table;
    use veryl_parser::text_table::{self, TextInfo};

    #[test]
    fn semantic_tokens_distinguish_types_values_and_instantiation_labels() {
        use semantic_legend::{DECLARATION, DEFAULT_LIBRARY, READONLY, TokenType};

        let text = "package Library {
    union Payload { word: u32, }
    struct Frame { payload: Payload, }
}
interface Bus {
    var ready: logic;
    modport Reader { ready: input, }
}
module Child #(param WIDTH: u32 = 4) (clk: input clock, enable: input logic) {}
module Top::<T: type> #(param WIDTH: u32 = 4, param Word: type = logic) (clk: input clock) {
    gen COUNT: u32 = WIDTH;
    gen Bits: type = logic<COUNT>;
    const LIMIT: u32 = COUNT;
    let enabled: logic = 1;
    var frame: Library::Frame;
    let counter = $clog2(LIMIT);
    inst bus: Bus;
    for index in 0..1 : children {
        inst child: Child #(WIDTH) (clk, enable: enabled);
    }
}
bind Top::<u32> <- probe_inst: Child #(WIDTH: 8) (clk, enable: enabled);
";
        let metadata = Metadata::create_default("token_kinds_test").unwrap();
        let path = PathBuf::from("token_kinds.veryl");
        let parser = Parser::parse(text, &path).unwrap();
        let analyzer = Analyzer::new(&metadata);
        let mut errors = analyzer.analyze_pass1("token_kinds_test", &parser.veryl);
        errors.extend(Analyzer::analyze_post_pass1());
        assert!(errors.is_empty(), "{errors:?}");

        let path_id = resource_table::get_path_id(path).unwrap();
        let tokens = collect_semantic_tokens(path_id, None, Some(&parser.veryl));
        let lines: Vec<_> = text.lines().collect();
        let mut line = 0;
        let mut column = 0;
        let mut actual = Vec::new();
        for token in tokens {
            line += token.delta_line as usize;
            column = if token.delta_line == 0 {
                column + token.delta_start as usize
            } else {
                token.delta_start as usize
            };
            actual.push((
                line + 1,
                &lines[line][column..column + token.length as usize],
                token.token_type,
                token.token_modifiers_bitset,
            ));
        }

        for (line, name, kind, modifiers) in [
            (1, "Library", TokenType::Namespace, DECLARATION),
            (2, "word", TokenType::Property, DECLARATION),
            (3, "payload", TokenType::Property, DECLARATION),
            (5, "Bus", TokenType::Interface, DECLARATION),
            (6, "ready", TokenType::Variable, DECLARATION),
            (7, "Reader", TokenType::Interface, DECLARATION),
            (7, "ready", TokenType::Property, DECLARATION),
            (10, "T", TokenType::TypeParameter, DECLARATION),
            (10, "WIDTH", TokenType::Variable, DECLARATION | READONLY),
            (10, "Word", TokenType::Type, DECLARATION),
            (11, "COUNT", TokenType::Variable, DECLARATION | READONLY),
            (12, "Bits", TokenType::Type, DECLARATION),
            (13, "LIMIT", TokenType::Variable, DECLARATION | READONLY),
            (14, "enabled", TokenType::Variable, DECLARATION),
            (15, "frame", TokenType::Variable, DECLARATION),
            (15, "Library", TokenType::Namespace, 0),
            (16, "$clog2", TokenType::Function, DEFAULT_LIBRARY),
            (17, "Bus", TokenType::Interface, 0),
            (18, "index", TokenType::Variable, DECLARATION),
            (19, "Child", TokenType::Type, 0),
            (19, "WIDTH", TokenType::Variable, READONLY),
            (19, "clk", TokenType::Property, 0),
            (19, "enable", TokenType::Parameter, 0),
            (19, "enabled", TokenType::Variable, 0),
            (22, "Child", TokenType::Type, 0),
            (22, "WIDTH", TokenType::Parameter, 0),
            (22, "enable", TokenType::Parameter, 0),
        ] {
            assert!(
                actual.contains(&(line, name, kind as u32, modifiers)),
                "missing {name} as {kind:?} on line {line}: {actual:?}"
            );
        }
        assert!(
            !actual
                .iter()
                .any(|&(_, name, _, modifiers)| { name == "Top" && modifiers & DECLARATION != 0 })
        );
    }

    #[test]
    fn source_cursor_matches_byte_position_across_unicode_and_line_breaks() {
        let samples = [
            "",
            "abc\ndef\nghi",
            "abc\r\ndef\r\nghi\r\n",
            "abc\rdef\rghi\r",
            "a😀é\r\nb🦀日本語\rc\x0Bd\x0Ce\u{0085}f\u{2028}g\u{2029}h",
            "/* 🦀 */\r\n\tlet x = 1;\r\n// 日本語😀\r\n",
        ];

        for text in samples {
            let rope = Rope::from_str(text);
            let mut pos = CursorPos {
                offset: 0,
                line: 0,
                column: 0,
            };
            // Verify monotonic traversal across every byte offset, including inside `\r\n`
            // and inside multi-byte UTF-8 sequences.
            for offset in 0..=text.len() {
                let expected = byte_position(&rope, offset);
                let mut probe = pos;
                let actual = SourceCursor::advance_pos(text, &mut probe, offset);
                assert_eq!(
                    (actual.line, actual.character),
                    expected,
                    "offset {offset} mismatch on {text:?}"
                );
                if offset % 2 == 0 {
                    pos = probe;
                }
            }
        }
    }

    #[test]
    fn semantic_tokens_cursor_matches_rope_on_crlf_unicode_and_multiline() {
        let definitions = concat!(
            "/* 🦀 */\r\n",
            "package Types {\r\n",
            "    enum State { Idle, Busy, }\r\n",
            "    struct Frame { state: State, }\r\n",
            "    type Word = logic<8>;\r\n",
            "    const WIDTH: u32 = 8;\r\n",
            "    function idle() -> State { return State::Idle; }\r\n",
            "}\r\n",
            "pub module Child #(\r\n",
            "    param WIDTH: u32 = 8,\r\n",
            "    param LANES: u32 = 1,\r\n",
            ") (i: input logic<WIDTH>, enable: input logic) {}\r\n",
        );
        let uses = concat!(
            "module Top #(param WIDTH: u32 = 8) (\r\n",
            "    out: output logic,\r\n",
            "    i: input logic<WIDTH>,\r\n",
            "    enabled: input logic,\r\n",
            ") {\r\n",
            "    /* 🦀 😀 日本語 */ let _state: Types::State = Types::State::Idle;\r\n",
            "    var _frame: Types::Frame;\r\n",
            "    var _word: Types::Word;\r\n",
            "    let _call: Types::State = Types::idle();\r\n",
            "    let _width: u32 = Types::WIDTH;\r\n",
            "    inst child:\r\n",
            "        Child #(WIDTH, LANES: WIDTH) (i, enable: enabled);\r\n",
            "    assign out = 0;\r\n",
            "}\r\n",
        );

        let metadata = Metadata::create_default("parity_test").unwrap();
        let analyzer = Analyzer::new(&metadata);
        let types = Parser::parse(definitions, &"parity_types.veryl").unwrap();
        let top = Parser::parse(uses, &"parity_top.veryl").unwrap();
        for syntax in [&types.veryl, &top.veryl] {
            let errors = analyzer.analyze_pass1("parity_test", syntax);
            assert!(errors.is_empty(), "{errors:?}");
        }
        let errors = Analyzer::analyze_post_pass1();
        assert!(errors.is_empty(), "{errors:?}");

        for path in ["parity_types.veryl", "parity_top.veryl"] {
            let path_id = resource_table::get_path_id(PathBuf::from(path)).unwrap();
            let syntax = if path == "parity_types.veryl" {
                &types.veryl
            } else {
                &top.veryl
            };
            let cursor = collect_semantic_tokens(path_id, None, Some(syntax));
            let rope = collect_semantic_tokens_with_rope(path_id, None, Some(syntax));
            assert_eq!(cursor, rope, "parity mismatch on {path}");
            assert!(!cursor.is_empty());
        }
    }

    #[test]
    fn encode_skips_multiline_and_boundary_tokens_identically() {
        let text = "a🦀\r\nb\u{2028}c\rd";
        let path = resource_table::insert_path(&PathBuf::from("synthetic_parity.veryl"));
        let text_id = text_table::set_current_text(TextInfo {
            text: text.to_string(),
            path,
        });
        let source = TokenSource::File {
            path,
            text: text_id,
        };
        let make = |pos: usize, length: usize| Token {
            id: resource_table::new_token_id(),
            text: resource_table::insert_str("x"),
            line: 1,
            column: 1,
            length: length as u32,
            pos: pos as u32,
            source,
        };

        let raw = vec![
            (make(0, 5), semantic_legend::TokenType::Variable, 0), // "a🦀"
            (make(5, 2), semantic_legend::TokenType::Variable, 0), // "\r\n" (line break, skipped)
            (make(6, 2), semantic_legend::TokenType::Variable, 0), // "\nb" (crosses line break, skipped)
            (make(7, 1), semantic_legend::TokenType::Property, 0), // "b"
            (make(8, 3), semantic_legend::TokenType::Property, 0), // "\u{2028}" (line break, skipped)
            (make(11, 1), semantic_legend::TokenType::Type, 0),    // "c"
            (make(13, 1), semantic_legend::TokenType::Enum, 0),    // "d" after lone \r
        ];
        assert_eq!(encode_with_cursor(raw.clone()), encode_with_rope(raw));
    }
}
