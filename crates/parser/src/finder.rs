use crate::veryl_grammar_trait::*;
use crate::veryl_token::{Token, VerylToken};
use crate::veryl_walker::VerylWalker;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstConnectionKind {
    Parameter,
    Port,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstConnection {
    pub component_path: Vec<Token>,
    pub inst_token: Token,
    pub kind: InstConnectionKind,
    pub is_shorthand: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructMemberTarget {
    pub type_path: Vec<Token>,
    pub member: Token,
}

fn scoped_identifier_tokens(arg: &ScopedIdentifier) -> Vec<Token> {
    let mut tokens = vec![arg.identifier().token];
    for x in &arg.scoped_identifier_list {
        tokens.push(x.identifier.identifier_token.token);
    }
    tokens
}

fn expression_identifier_tokens(arg: &ExpressionIdentifier) -> Vec<Token> {
    let mut tokens = scoped_identifier_tokens(&arg.scoped_identifier);
    for x in &arg.expression_identifier_list0 {
        tokens.push(x.identifier.identifier_token.token);
    }
    tokens
}

#[derive(Default)]
pub struct Finder {
    pub line: u32,
    pub column: u32,
    pub token: Option<Token>,
    pub token_group: Vec<Token>,
    pub hit: bool,
    pub inst_connection: Option<InstConnection>,
    pub struct_member: Option<StructMemberTarget>,
    group_hit: bool,
    in_group: bool,
    lock_group: bool,
    active_group: Option<Vec<Token>>,
    current_inst: Option<(Vec<Token>, Token)>,
    current_struct_type: Option<Vec<Token>>,
}

impl Finder {
    pub fn new() -> Self {
        Default::default()
    }

    fn walk_token_group(&mut self, f: impl FnOnce(&mut Self)) {
        let prev_group = self.active_group.take();
        let prev_group_hit = self.group_hit;
        let prev_in_group = self.in_group;
        self.active_group = Some(Vec::new());
        self.group_hit = false;
        self.in_group = false;

        f(self);

        let finished = self.active_group.take().unwrap_or_default();
        if self.group_hit && !self.lock_group {
            self.token_group = finished;
            self.lock_group = true;
        }
        self.active_group = prev_group;
        self.group_hit = prev_group_hit;
        self.in_group = prev_in_group;
    }

    fn walk_scoped_identifier_segments(&mut self, arg: &ScopedIdentifier) {
        self.in_group = true;
        match &*arg.scoped_identifier_group {
            ScopedIdentifierGroup::IdentifierScopedIdentifierOpt(x) => {
                self.identifier(&x.identifier);
                self.in_group = false;
                if let Some(ref x) = x.scoped_identifier_opt {
                    self.with_generic_argument(&x.with_generic_argument);
                }
            }
            ScopedIdentifierGroup::DollarIdentifier(x) => {
                self.dollar_identifier(&x.dollar_identifier);
                self.in_group = false;
            }
        }
        for x in &arg.scoped_identifier_list {
            self.colon_colon(&x.colon_colon);
            self.in_group = true;
            self.identifier(&x.identifier);
            self.in_group = false;
            if let Some(ref x) = x.scoped_identifier_opt0 {
                self.with_generic_argument(&x.with_generic_argument);
            }
        }
    }

    fn visit_inst_item(
        &mut self,
        identifier: &Identifier,
        kind: InstConnectionKind,
        is_shorthand: bool,
    ) {
        let was_hit = self.hit;
        self.identifier(identifier);
        if !was_hit
            && self.hit
            && let Some((component_path, inst_token)) = self.current_inst.as_ref()
        {
            self.inst_connection = Some(InstConnection {
                component_path: component_path.clone(),
                inst_token: *inst_token,
                kind,
                is_shorthand,
            });
        }
    }
}

impl VerylWalker for Finder {
    /// Semantic action for non-terminal 'VerylToken'
    fn veryl_token(&mut self, arg: &VerylToken) {
        let is_target = arg.token.line == self.line
            && arg.token.column <= self.column
            && arg.token.length > 0
            && self.column <= arg.token.end_column();
        if is_target {
            self.token = Some(arg.token);
            self.hit = true;
        }
        if self.in_group && !self.lock_group && !self.group_hit {
            if let Some(group) = &mut self.active_group {
                group.push(arg.token);
            }
            if is_target {
                self.group_hit = true;
            }
        }
    }

    /// Semantic action for non-terminal 'HierarchicalIdentifier'
    fn hierarchical_identifier(&mut self, arg: &HierarchicalIdentifier) {
        self.walk_token_group(|this| {
            this.in_group = true;
            this.identifier(&arg.identifier);
            this.in_group = false;
            for x in &arg.hierarchical_identifier_list {
                this.select(&x.select);
            }
            for x in &arg.hierarchical_identifier_list0 {
                this.dot(&x.dot);
                this.in_group = true;
                this.identifier(&x.identifier);
                this.in_group = false;
                for x in &x.hierarchical_identifier_list0_list {
                    this.select(&x.select);
                }
            }
        });
    }

    /// Semantic action for non-terminal 'ScopedIdentifier'
    fn scoped_identifier(&mut self, arg: &ScopedIdentifier) {
        self.walk_token_group(|this| {
            this.walk_scoped_identifier_segments(arg);
        });
    }

    /// Semantic action for non-terminal 'ExpressionIdentifier'
    fn expression_identifier(&mut self, arg: &ExpressionIdentifier) {
        self.walk_token_group(|this| {
            this.walk_scoped_identifier_segments(&arg.scoped_identifier);
            if let Some(ref x) = arg.expression_identifier_opt {
                this.width(&x.width);
            }
            for x in &arg.expression_identifier_list {
                this.select(&x.select);
            }
            for x in &arg.expression_identifier_list0 {
                this.dot(&x.dot);
                this.in_group = true;
                this.identifier(&x.identifier);
                this.in_group = false;
                for x in &x.expression_identifier_list0_list {
                    this.select(&x.select);
                }
            }
        });
    }

    /// Semantic action for non-terminal 'GenericArgIdentifier'
    fn generic_arg_identifier(&mut self, arg: &GenericArgIdentifier) {
        self.walk_token_group(|this| {
            this.walk_scoped_identifier_segments(&arg.scoped_identifier);
            for x in &arg.generic_arg_identifier_list {
                this.dot(&x.dot);
                this.in_group = true;
                this.identifier(&x.identifier);
                this.in_group = false;
            }
        });
    }

    /// Semantic action for non-terminal 'IdentifierFactor'
    fn identifier_factor(&mut self, arg: &IdentifierFactor) {
        self.expression_identifier(&arg.expression_identifier);
        if let Some(ref x) = arg.identifier_factor_opt {
            match x.identifier_factor_opt_group.as_ref() {
                IdentifierFactorOptGroup::FunctionCall(x) => {
                    self.function_call(&x.function_call);
                }
                IdentifierFactorOptGroup::StructConstructor(x) => {
                    let prev_struct = self
                        .current_struct_type
                        .replace(expression_identifier_tokens(&arg.expression_identifier));
                    self.struct_constructor(&x.struct_constructor);
                    self.current_struct_type = prev_struct;
                }
            }
        }
    }

    /// Semantic action for non-terminal 'StructConstructorItem'
    fn struct_constructor_item(&mut self, arg: &StructConstructorItem) {
        let was_hit = self.hit;
        self.identifier(&arg.identifier);
        if !was_hit
            && self.hit
            && let Some(type_path) = self.current_struct_type.as_ref()
        {
            self.struct_member = Some(StructMemberTarget {
                type_path: type_path.clone(),
                member: arg.identifier.identifier_token.token,
            });
        }
        self.colon(&arg.colon);
        self.expression(&arg.expression);
    }

    /// Semantic action for non-terminal 'ComponentInstantiation'
    fn component_instantiation(&mut self, arg: &ComponentInstantiation) {
        self.identifier(&arg.identifier);
        self.colon(&arg.colon);
        if let Some(ref x) = arg.component_instantiation_opt {
            self.clock_domain(&x.clock_domain);
        }
        self.scoped_identifier(&arg.scoped_identifier);
        if let Some(ref x) = arg.component_instantiation_opt0 {
            self.array(&x.array);
        }
        let prev_inst = self.current_inst.replace((
            scoped_identifier_tokens(&arg.scoped_identifier),
            arg.identifier.identifier_token.token,
        ));
        if let Some(ref x) = arg.component_instantiation_opt1 {
            self.inst_parameter(&x.inst_parameter);
        }
        if let Some(ref x) = arg.component_instantiation_opt2 {
            self.inst_port(&x.inst_port);
        }
        self.current_inst = prev_inst;
    }

    /// Semantic action for non-terminal 'InstParameterItem'
    fn inst_parameter_item(&mut self, arg: &InstParameterItem) {
        self.visit_inst_item(
            &arg.identifier,
            InstConnectionKind::Parameter,
            arg.inst_parameter_item_opt.is_none(),
        );
        if let Some(ref x) = arg.inst_parameter_item_opt {
            self.colon(&x.colon);
            self.expression(&x.expression);
        }
    }

    /// Semantic action for non-terminal 'InstPortItem'
    fn inst_port_item(&mut self, arg: &InstPortItem) {
        self.visit_inst_item(
            &arg.identifier,
            InstConnectionKind::Port,
            arg.inst_port_item_opt.is_none(),
        );
        if let Some(ref x) = arg.inst_port_item_opt {
            self.colon(&x.colon);
            self.expression(&x.expression);
        }
    }

    /// Semantic action for non-terminal 'Veryl'
    fn veryl(&mut self, arg: &Veryl) {
        self.token = None;
        self.hit = false;
        self.lock_group = false;
        self.group_hit = false;
        self.in_group = false;
        self.token_group.clear();
        self.active_group = None;
        self.inst_connection = None;
        self.struct_member = None;
        self.current_inst = None;
        self.current_struct_type = None;

        self.start(&arg.start);
        for x in &arg.veryl_list {
            self.description_group(&x.description_group);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Parser;

    fn find_at(code: &str, needle: &str, occurrence: usize) -> Finder {
        let parser = Parser::parse(code, &"").unwrap();
        let mut search_from = 0;
        let mut offset = None;
        for _ in 0..=occurrence {
            let rel = code[search_from..].find(needle).unwrap();
            let pos = search_from + rel;
            offset = Some(pos);
            search_from = pos + needle.len();
        }
        let offset = offset.unwrap();
        let line = code[..offset].bytes().filter(|&b| b == b'\n').count() as u32 + 1;
        let line_start = code[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let column = code[line_start..offset].chars().count() as u32 + 1;

        let mut finder = Finder::new();
        finder.line = line;
        finder.column = column;
        finder.veryl(&parser.veryl);
        finder
    }

    fn group_texts(finder: &Finder) -> Vec<String> {
        finder
            .token_group
            .iter()
            .map(|t| t.text.to_string())
            .collect()
    }

    #[test]
    fn truncates_scoped_and_member_paths_at_hovered_segment() {
        let code = r#"
package Pkg {
    enum State { Idle }
    struct Packet { field: logic }
}
module Top (clk: input logic) {
    var arr: Pkg::Packet [4];
    var idx: u32;
    let _s: Pkg::State = Pkg::State::Idle;
    let _f: logic = arr[idx].field;
}
"#;
        let f_pkg = find_at(code, "Pkg::State::Idle", 0);
        assert_eq!(f_pkg.token.unwrap().text.to_string(), "Pkg");
        assert_eq!(group_texts(&f_pkg), vec!["Pkg"]);

        let f_state = find_at(code, "State::Idle", 0);
        assert_eq!(f_state.token.unwrap().text.to_string(), "State");
        assert_eq!(group_texts(&f_state), vec!["Pkg", "State"]);

        let f_idle = find_at(code, "Idle", 1);
        assert_eq!(f_idle.token.unwrap().text.to_string(), "Idle");
        assert_eq!(group_texts(&f_idle), vec!["Pkg", "State", "Idle"]);

        let f_arr = find_at(code, "arr[idx]", 0);
        assert_eq!(f_arr.token.unwrap().text.to_string(), "arr");
        assert_eq!(group_texts(&f_arr), vec!["arr"]);

        let f_idx = find_at(code, "idx].field", 0);
        assert_eq!(f_idx.token.unwrap().text.to_string(), "idx");
        assert_eq!(group_texts(&f_idx), vec!["idx"]);

        let f_field = find_at(code, "field;", 0);
        assert_eq!(f_field.token.unwrap().text.to_string(), "field");
        assert_eq!(group_texts(&f_field), vec!["arr", "field"]);
    }

    #[test]
    fn preserves_generic_path_segments() {
        let code = r#"
package GenericPkg::<W: u32> {
    const VAL: logic<W> = 0;
}
module Top #(param P: u32 = 8) {
    let _v: logic<P> = GenericPkg::<P>::VAL;
}
"#;
        let f_base = find_at(code, "GenericPkg::<P>::VAL", 0);
        assert_eq!(f_base.token.unwrap().text.to_string(), "GenericPkg");
        assert_eq!(group_texts(&f_base), vec!["GenericPkg"]);

        let f_arg = find_at(code, "P>::VAL", 0);
        assert_eq!(f_arg.token.unwrap().text.to_string(), "P");
        assert_eq!(group_texts(&f_arg), vec!["P"]);

        let f_member = find_at(code, "VAL;", 0);
        assert_eq!(f_member.token.unwrap().text.to_string(), "VAL");
        assert_eq!(group_texts(&f_member), vec!["GenericPkg", "VAL"]);
    }

    #[test]
    fn captures_inst_connection_and_struct_constructor_context() {
        let code = r#"
package Types {
    struct Inner { x: logic }
    struct Outer { inner: Inner, y: logic }
}
module Child #(param WIDTH: u32 = 1, param LANES: u32 = 1) (
    clk: input logic,
    en: input logic,
) {}
module Top (clk: input logic, enabled: input logic) {
    const WIDTH: u32 = 4;
    inst u: Child #(WIDTH, LANES: 2) (clk, en: enabled);
    let _o: Types::Outer = Types::Outer'{ inner: Types::Inner'{ x: 1 }, y: 0 };
}
"#;
        let f_sh_param = find_at(code, "WIDTH, LANES", 0);
        assert_eq!(
            f_sh_param.inst_connection,
            Some(InstConnection {
                component_path: vec![
                    f_sh_param.inst_connection.as_ref().unwrap().component_path[0]
                ],
                inst_token: f_sh_param.inst_connection.as_ref().unwrap().inst_token,
                kind: InstConnectionKind::Parameter,
                is_shorthand: true,
            })
        );
        assert_eq!(
            f_sh_param.inst_connection.as_ref().unwrap().component_path[0]
                .text
                .to_string(),
            "Child"
        );
        assert_eq!(
            f_sh_param
                .inst_connection
                .as_ref()
                .unwrap()
                .inst_token
                .text
                .to_string(),
            "u"
        );

        let f_ex_param = find_at(code, "LANES: 2", 0);
        let conn = f_ex_param.inst_connection.unwrap();
        assert_eq!(conn.kind, InstConnectionKind::Parameter);
        assert!(!conn.is_shorthand);

        let f_sh_port = find_at(code, "clk, en:", 0);
        let conn = f_sh_port.inst_connection.unwrap();
        assert_eq!(conn.kind, InstConnectionKind::Port);
        assert!(conn.is_shorthand);

        let f_ex_port_label = find_at(code, "en: enabled", 0);
        let conn = f_ex_port_label.inst_connection.unwrap();
        assert_eq!(conn.kind, InstConnectionKind::Port);
        assert!(!conn.is_shorthand);

        let f_ex_port_rhs = find_at(code, "enabled);", 0);
        assert!(f_ex_port_rhs.inst_connection.is_none());

        let f_nested_x = find_at(code, "x: 1", 0);
        let sm = f_nested_x.struct_member.unwrap();
        let tp: Vec<_> = sm.type_path.iter().map(|t| t.text.to_string()).collect();
        assert_eq!(tp, vec!["Types", "Inner"]);
        assert_eq!(sm.member.text.to_string(), "x");

        let f_outer_y = find_at(code, "y: 0", 0);
        let sm = f_outer_y.struct_member.unwrap();
        let tp: Vec<_> = sm.type_path.iter().map(|t| t.text.to_string()).collect();
        assert_eq!(tp, vec!["Types", "Outer"]);
        assert_eq!(sm.member.text.to_string(), "y");
    }
}
