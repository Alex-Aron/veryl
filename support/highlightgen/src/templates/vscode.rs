use crate::templates::Template;
use handlebars::Handlebars;
use std::path::PathBuf;

const TMPL: &str = r###"{{#*inline "identifier"}}(?:r#)?[a-zA-Z_][a-zA-Z0-9_$]*{{/inline~}}
{{#*inline "scopedName"}}(?:r#|\\$)?[a-zA-Z_][a-zA-Z0-9_$]*{{/inline~}}
{{#*inline "inlineGap"}}[ \t]*(?:/\\*[^\\n]*?\\*/[ \t]*)*{{/inline~}}
{{#*inline "valueBound"}}{{> inlineGap}}:{{> inlineGap}}(?:[piu](?:8|16|32|64)|f32|f64|bbool|lbool|string)\\b{{/inline~}}
{{#*inline "genericArguments"}}::<(?<arguments>(?:[^<>\\n]|<\\g<arguments>>)*)>{{/inline~}}
{{#*inline "instanceEnd"}}(?=[;#()\\[{},>])|(?<![a-zA-Z0-9_$])(?=(?:pub|module|interface|package|function|struct|union|enum|type|gen|modport|const|param|assign|var|let|inst|bind|embed)\\b){{/inline~}}
{{#*inline "declaration"}}
				{
					"begin": "(?<![a-zA-Z0-9_$]){{keyword}}(?![a-zA-Z0-9_$])",
					"beginCaptures": {
						"0": {
							"name": "keyword.other.veryl"
						}
					},
					"end": "{{#if typed}}({{> identifier}})(?={{> inlineGap}}:{{> inlineGap}}type(?![a-zA-Z0-9_$]))|{{/if}}({{> identifier}})|(?=\\S)(?!//|/\\*)",
					"endCaptures": {
{{#if typed}}
						"1": {
							"name": "entity.name.type.veryl"
						},
{{/if}}
						"{{#if typed}}2{{else}}1{{/if}}": {
								"name": "{{scope}}.veryl"
						}
					},
					"patterns": [
						{
							"include": "#comments"
						}
					]
				}{{/inline~}}
{
	"$schema": "https://raw.githubusercontent.com/martinring/tmlanguage/master/tmlanguage.json",
	"name": "Veryl",
	"fileTypes" : [
		"veryl"
	],
	"patterns": [
		{
			"include": "#embeds"
		},
		{
			"include": "#attributes"
		},
		{
			"include": "#instantiations"
		},
		{
			"include": "#declarations"
		},
		{
			"include": "#imports"
		},
		{
			"include": "#generics"
		},
		{
			"include": "#keywords"
		},
		{
			"include": "#widths"
		},
		{
			"include": "#storages"
		},
		{
			"include": "#strings"
		},
		{
			"include": "#comments"
		},
		{
			"include": "#numbers"
		},
		{
			"include": "#clock-domains"
		},
		{
			"include": "#operators"
		},
		{
			"include": "#identifiers"
		}
	],
	"repository": {
		"keywords": {
			"patterns": [
				{
					"name": "keyword.control.veryl",
					"match": "(?<![a-zA-Z0-9_$])({{#each conditional}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}}|{{#each repeat}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}})(?![a-zA-Z0-9_$])"
				},
				{
					"name": "keyword.other.veryl",
					"match": "(?<![a-zA-Z0-9_$])({{#each structure}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}}|{{#each statement}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}}|{{#each literal}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}})(?![a-zA-Z0-9_$])"
				}
			]
		},
		"storages": {
			"patterns": [
				{
					"name": "storage.type.veryl",
					"match": "(?<![a-zA-Z0-9_$])({{#each type}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}})(?![a-zA-Z0-9_$])"
				},
				{
					"name": "storage.modifier.veryl",
					"match": "(?<![a-zA-Z0-9_$])({{#each direction}}{{{this}}}{{#unless @last}}|{{/unless}}{{/each}})(?![a-zA-Z0-9_$])"
				}
			]
		},
		"strings": {
			"name": "string.quoted.double.veryl",
			"begin": "\"",
			"end": "\"",
			"patterns": [
				{
					"name": "constant.character.escape.veryl",
					"match": "\\\\."
				}
			]
		},
		"comments": {
			"patterns": [
				{
					"begin": "/\\*",
					"beginCaptures": {
						"0": {
							"name": "punctuation.definition.comment.veryl"
						}
					},
					"end": "\\*/",
					"endCaptures": {
						"0": {
							"name": "punctuation.definition.comment.veryl"
						}
					},
					"name": "comment.block.veryl"
				},
				{
					"begin": "//",
					"beginCaptures": {
						"0": {
							"name": "punctuation.definition.comment.veryl"
						}
					},
					"end": "$\\n?",
					"name": "comment.line.double-slash.veryl"
				}
			]
		},
		"declarations": {
			"patterns": [
				{
					"comment": "A generic value parameter can appear alone in a hover signature.",
					"name": "constant.other.veryl",
					"match": "\\A{{> identifier}}(?={{> valueBound}}[ \t]*(?:=|$))"
				},
{{> declaration keyword="module" scope="entity.name.type.module"}},
{{> declaration keyword="interface" scope="entity.name.type.interface"}},
{{> declaration keyword="package" scope="entity.name.type.namespace"}},
{{> declaration keyword="function" scope="entity.name.function"}},
{{> declaration keyword="struct" scope="entity.name.type.struct"}},
{{> declaration keyword="union" scope="entity.name.type.union"}},
{{> declaration keyword="enum" scope="entity.name.type.enum"}},
{{> declaration keyword="type" scope="entity.name.type"}},
{{> declaration keyword="modport" scope="entity.name.type.interface.modport"}},
{{> declaration keyword="param" scope="constant.other" typed=true}},
{{> declaration keyword="const" scope="constant.other" typed=true}},
{{> declaration keyword="gen" scope="constant.other" typed=true}}

			]
		},
		"instantiations": {
			"patterns": [
				{
					"begin": "(?<![a-zA-Z0-9_$])inst(?![a-zA-Z0-9_$])",
					"beginCaptures": {
						"0": {
							"name": "keyword.other.veryl"
						}
					},
					"end": "{{> instanceEnd}}",
					"patterns": [
						{
							"include": "#comments"
						},
						{
							"include": "#instance-name"
						}
					]
				},
				{
					"begin": "(?<![a-zA-Z0-9_$])bind(?![a-zA-Z0-9_$])",
					"beginCaptures": {
						"0": {
							"name": "keyword.other.veryl"
						}
					},
					"end": "{{> instanceEnd}}",
					"patterns": [
						{
							"include": "#comments"
						},
						{
							"begin": "<-",
							"beginCaptures": {
								"0": {
									"name": "keyword.operator.veryl"
								}
							},
							"end": "{{> instanceEnd}}",
							"patterns": [
								{
									"include": "#comments"
								},
								{
									"include": "#instance-name"
								}
							]
						},
						{
							"include": "#generics"
						},
						{
							"include": "#operators"
						},
						{
							"include": "#identifiers"
						}
					]
				}
			]
		},
		"instance-name": {
			"begin": "{{> identifier}}",
			"beginCaptures": {
				"0": {
					"name": "variable.other.identifier.veryl"
				}
			},
			"end": "{{> instanceEnd}}",
			"patterns": [
				{
					"include": "#comments"
				},
				{
					"begin": ":(?!:)",
					"end": "{{> instanceEnd}}",
					"patterns": [
						{
							"include": "#comments"
						},
						{
							"include": "#clock-domains"
						},
						{
							"include": "#generics"
						},
						{
							"name": "variable.other.identifier.veryl",
							"match": "{{> scopedName}}(?={{> inlineGap}}(?:{{> genericArguments}})?{{> inlineGap}}::(?!<))"
						},
						{
							"name": "variable.other.identifier.veryl",
							"match": "{{> scopedName}}(?={{> inlineGap}}::<)(?!{{> inlineGap}}{{> genericArguments}})"
						},
						{
							"include": "#operators"
						},
						{
							"name": "entity.name.type.module.veryl",
							"match": "{{> scopedName}}"
						}
					]
				}
			]
		},
		"clock-domains": {
			"begin": "'(?=[a-zA-Z_ \\t]|\\n|/)",
			"beginCaptures": {
				"0": {
					"name": "punctuation.definition.clock-domain.veryl"
				}
			},
			"end": "({{> identifier}})|(?=\\S)(?!//|/\\*)",
			"endCaptures": {
				"1": {
					"name": "constant.language.clock-domain.veryl"
				}
			},
			"patterns": [
				{
					"include": "#comments"
				}
			]
		},
		"attributes": {
			"name": "meta.attribute.veryl",
			"begin": "#\\[",
			"beginCaptures": {
				"0": {
					"name": "punctuation.definition.attribute.begin.veryl"
				}
			},
			"end": "(\\])|(?=[;{}])",
			"endCaptures": {
				"1": {
					"name": "punctuation.definition.attribute.end.veryl"
				}
			},
			"patterns": [
				{
					"include": "#comments"
				},
				{
					"include": "#strings"
				},
				{
					"name": "entity.other.attribute-name.veryl",
					"match": "{{> identifier}}(?={{> inlineGap}}(?:\\(|\\]))"
				},
				{
					"include": "#identifiers"
				}
			]
		},
		"embeds": {
			"begin": "(?<![a-zA-Z0-9_$])embed(?![a-zA-Z0-9_$])",
			"beginCaptures": {
				"0": {
					"name": "keyword.other.veryl"
				}
			},
			"end": "(?<=\\}\\}\\})|(?=[;}])",
			"patterns": [
				{
					"include": "#comments"
				},
				{
					"contentName": "meta.embedded.block.veryl",
					"begin": "[{]{3}",
					"end": "[}]{3}",
					"patterns": [
						{
							"include": "#embed-content"
						}
					]
				},
				{
					"include": "#identifiers"
				}
			]
		},
		"embed-content": {
			"patterns": [
				{
					"match": "\\\\[^{}]"
				},
				{
					"name": "meta.interpolation.veryl",
					"begin": "\\\\[{]",
					"end": "\\\\[}]",
					"patterns": [
						{
							"include": "#comments"
						},
						{
							"include": "#generics"
						},
						{
							"include": "#operators"
						},
						{
							"include": "#identifiers"
						}
					]
				},
				{
					"begin": "[{]",
					"end": "[}]",
					"patterns": [
						{
							"include": "#embed-content"
						}
					]
				}
			]
		},
		"imports": {
			"begin": "(?<![a-zA-Z0-9_$])import(?![a-zA-Z0-9_$])",
			"beginCaptures": {
				"0": {
					"name": "keyword.other.veryl"
				}
			},
			"end": ";",
			"patterns": [
				{
					"name": "punctuation.definition.wildcard.veryl",
					"match": "\\*"
				},
				{
					"include": "$self"
				}
			]
		},
		"widths": {
			"begin": "(?<![a-zA-Z0-9_$])(logic|bit|clock(?:_posedge|_negedge)?|reset(?:_(?:async|sync)_(?:high|low))?)[ \t]*<(?![<=:])",
			"beginCaptures": {
				"1": {
					"name": "storage.type.veryl"
				}
			},
			"end": ">|(?=[;{}])",
			"patterns": [
				{
					"include": "#keywords"
				},
				{
					"include": "#storages"
				},
				{
					"name": "constant.other.veryl",
					"match": "(?<![a-zA-Z0-9_$]){{> identifier}}(?![a-zA-Z0-9_$]|{{> inlineGap}}(?:::|\\())"
				},
				{
					"include": "$self"
				}
			]
		},
		"generics": {
			"begin": "(::)(<)",
			"beginCaptures": {
				"1": {
					"name": "punctuation.separator.namespace.veryl"
				},
				"2": {
					"name": "punctuation.definition.generic.begin.veryl"
				}
			},
			"end": "(>)|(?=[;{}])",
			"endCaptures": {
				"1": {
					"name": "punctuation.definition.generic.end.veryl"
				}
			},
			"patterns": [
				{
					"name": "keyword.other.veryl",
					"match": "(?<![a-zA-Z0-9_$])inst(?![a-zA-Z0-9_$])"
				},
				{
					"name": "constant.other.veryl",
					"match": "{{> identifier}}(?={{> valueBound}})"
				},
				{
					"include": "$self"
				}
			]
		},
		"numbers": {
			"patterns": [
				{
					"name": "constant.numeric.integer.veryl",
					"match": "(?<![a-zA-Z0-9_$])(?:[0-9]+(?:_[0-9]+)*)?'(?:s?[bodh][0-9a-fA-FxzXZ]+(?:_[0-9a-fA-FxzXZ]+)*|[01xzXZ])(?![a-zA-Z0-9_$])"
				},
				{
					"name": "constant.numeric.float.veryl",
					"match": "(?<![a-zA-Z0-9_$])[0-9]+(?:_[0-9]+)*\\.[0-9]+(?:_[0-9]+)*(?:[eE][+-]?[0-9]+(?:_[0-9]+)*)?(?![a-zA-Z0-9_$])"
				},
				{
					"name": "constant.numeric.integer.veryl",
					"match": "(?<![a-zA-Z0-9_$])[0-9]+(?:_[0-9]+)*(?![a-zA-Z0-9_$])"
				}
			]
		},
		"operators": {
			"patterns": [
				{
					"name": "punctuation.separator.namespace.veryl",
					"match": "::"
				},
				{
					"name": "keyword.operator.veryl",
					"match": "<<<=|>>>=|<<=|>>=|<<<|>>>|<<|>>|==\\?|!=\\?|==|!=|<=|>=|<:|>:|<>|->|<-|\\+:|-:|\\.\\.=|\\.\\.|\\*\\*|\\|\\||&&|~[&|^]|[+*/%&|^\\-]=|[=+*/%&|^~!?\\-]"
				}
			]
		},
		"identifiers": {
			"patterns": [
				{
					"match": "(?<![a-zA-Z0-9_$])(?:r#|\\$)?[a-zA-Z_][a-zA-Z0-9_$]*",
					"name": "variable.other.identifier.veryl"
				}
			]
		}
	},
	"scopeName": "source.veryl"
}
"###;

pub struct Vscode;

impl Template for Vscode {
    fn apply(&self, keywords: &crate::keywords::Keywords) -> String {
        let mut handlebars = Handlebars::new();
        handlebars.register_escape_fn(handlebars::no_escape);
        handlebars.render_template(TMPL, &keywords).unwrap()
    }

    fn path(&self) -> PathBuf {
        PathBuf::from("support/vscode/syntaxes/veryl.tmLanguage.json")
    }
}
