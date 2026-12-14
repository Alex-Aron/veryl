import * as assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { loadWASM, OnigScanner, OnigString } from 'vscode-oniguruma';
import { IGrammar, INITIAL, parseRawGrammar, Registry } from 'vscode-textmate';

suite('Veryl TextMate grammar', () => {
    let grammar: IGrammar;

    suiteSetup(async () => {
        const wasm = await readFile(require.resolve('vscode-oniguruma/release/onig.wasm'));
        await loadWASM(wasm);
        const grammarPath = resolve(__dirname, '../../../syntaxes/veryl.tmLanguage.json');
        const registry = new Registry({
            onigLib: Promise.resolve({
                createOnigScanner: patterns => new OnigScanner(patterns),
                createOnigString: text => new OnigString(text),
            }),
            loadGrammar: async scope =>
                scope === 'source.veryl'
                    ? parseRawGrammar(await readFile(grammarPath, 'utf8'), grammarPath)
                    : null,
        });
        const loaded = await registry.loadGrammar('source.veryl');
        assert.ok(loaded);
        grammar = loaded;
    });

    function scopedTokens(source: string, prefix: string): [string, string][] {
        const matches: [string, string][] = [];
        let ruleStack = INITIAL;
        for (const line of source.split('\n')) {
            const result = grammar.tokenizeLine(line, ruleStack);
            ruleStack = result.ruleStack;
            for (const token of result.tokens) {
                const scope = token.scopes[token.scopes.length - 1];
                if (scope?.startsWith(prefix)) {
                    matches.push([line.slice(token.startIndex, token.endIndex), scope]);
                }
            }
        }
        return matches;
    }

    test('scopes complete numeric literals and operators', () => {
        const line = "8'hff 16'shff_ff 'b01xz '0 1_024 1.5 1.25e-2 data_42 var$10";
        assert.deepEqual(scopedTokens(line, 'constant.numeric'), [
            ["8'hff", 'constant.numeric.integer.veryl'],
            ["16'shff_ff", 'constant.numeric.integer.veryl'],
            ["'b01xz", 'constant.numeric.integer.veryl'],
            ["'0", 'constant.numeric.integer.veryl'],
            ['1_024', 'constant.numeric.integer.veryl'],
            ['1.5', 'constant.numeric.float.veryl'],
            ['1.25e-2', 'constant.numeric.float.veryl'],
        ]);
        assert.deepEqual(
            scopedTokens('connect left <> right; value <<<= 2; Pkg::State::Idle', 'keyword.operator')
                .map(([text]) => text),
            ['<>', '<<<='],
        );
        assert.deepEqual(
            scopedTokens('Pkg::State::Idle', 'punctuation.separator.namespace').map(([text]) => text),
            ['::', '::'],
        );
    });

    test('scopes nested generic delimiters and import wildcards', () => {
        const source = [
            'let width: u32 = Types::<',
            '    Inner::<8>>::WIDTH;',
            'import Pkg:: /* wildcard */',
            '    *;',
            'let shifted: u32 = width >> 1;',
            'let doubled: u32 = width * 2;',
        ].join('\n');
        assert.deepEqual(
            scopedTokens(source, 'punctuation.definition.generic').map(([text]) => text),
            ['<', '<', '>', '>'],
        );
        assert.deepEqual(scopedTokens(source, 'punctuation.definition.wildcard'), [
            ['*', 'punctuation.definition.wildcard.veryl'],
        ]);
        assert.deepEqual(
            scopedTokens(source, 'keyword.operator').map(([text]) => text),
            ['=', '=', '>>', '=', '*'],
        );
    });

    test('scopes declared names across comments and line breaks', () => {
        const text = [
            'module Top {}',
            'interface Bus {}',
            'package Pkg {}',
            'function // declaration',
            '    /* name */ r#module() {}',
            'struct Word {}',
            'enum State {}',
        ].join('\n');
        assert.deepEqual(scopedTokens(text, 'entity.name'), [
            ['Top', 'entity.name.type.module.veryl'],
            ['Bus', 'entity.name.type.interface.veryl'],
            ['Pkg', 'entity.name.type.namespace.veryl'],
            ['r#module', 'entity.name.function.veryl'],
            ['Word', 'entity.name.type.struct.veryl'],
            ['State', 'entity.name.type.enum.veryl'],
        ]);
    });

    test('preserves comments, strings, raw identifiers and abstract interface ports', () => {
        const text = [
            '/* module Hidden {}',
            "    8'hff <> */",
            '"enum Hidden {} 123 <>";',
            '// function hidden() {}',
            'r#if module$0;',
            'bus: interface, value: input logic,',
        ].join('\n');
        assert.deepEqual(scopedTokens(text, 'entity.name'), []);
        assert.deepEqual(scopedTokens(text, 'constant.numeric'), []);
        assert.deepEqual(scopedTokens(text, 'keyword.operator'), []);
        assert.deepEqual(scopedTokens(text, 'variable.other.identifier').map(([word]) => word),
            ['r#if', 'module$0', 'bus', 'value']);
        assert.deepEqual(scopedTokens(text, 'storage.modifier').map(([word]) => word), ['input']);
    });

    test('scopes value and type declarations separately', () => {
        const text = [
            'module Top #(param WIDTH: u32 = 8, param Word: type = u32) {',
            '    const /* comment */',
            '        r#const = WIDTH;',
            '    gen Value: u32 = WIDTH;',
            '    gen Data /* kind */: type = logic<WIDTH>;',
            '    union Payload { word: Word, }',
            '    type Counter = u32;',
            '    // param Hidden: u32',
            '}',
            'interface Bus { modport Monitor { ready: input } }',
        ].join('\n');
        assert.deepEqual(scopedTokens(text, 'constant.other'), [
            ['WIDTH', 'constant.other.veryl'],
            ['r#const', 'constant.other.veryl'],
            ['Value', 'constant.other.veryl'],
            ['WIDTH', 'constant.other.veryl'],
        ]);
        assert.deepEqual(scopedTokens(text, 'entity.name.type'), [
            ['Top', 'entity.name.type.module.veryl'],
            ['Word', 'entity.name.type.veryl'],
            ['Data', 'entity.name.type.veryl'],
            ['Payload', 'entity.name.type.union.veryl'],
            ['Counter', 'entity.name.type.veryl'],
            ['Bus', 'entity.name.type.interface.veryl'],
            ['Monitor', 'entity.name.type.interface.modport.veryl'],
        ]);
    });

    test('highlights width parameters in hover signatures without semantic tokens', () => {
        assert.deepEqual(scopedTokens('WIDTH: u32', 'constant.other'), [
            ['WIDTH', 'constant.other.veryl'],
        ]);
        const text = [
            'module Adder::<T: type, WIDTH: u32> #(param LANES: u32 = 4) (',
            '    a: input logic<WIDTH>,',
            '    b: input bit<Types::WIDTH + 1, LANES>,',
            '    sum: output logic<$clog2(depth)>,',
            ')',
            'let data: logic<8> = WIDTH;',
            'assign flag = left <: right; // logic<HIDDEN>',
        ].join('\n');
        assert.deepEqual(scopedTokens(text, 'constant.other').map(([word]) => word),
            ['WIDTH', 'LANES', 'WIDTH', 'WIDTH', 'LANES', 'depth']);
        assert.deepEqual(scopedTokens(text, 'variable.other.identifier').map(([word]) => word),
            ['T', 'a', 'b', 'Types', 'sum', '$clog2', 'data', 'WIDTH', 'flag', 'left', 'right']);
        assert.deepEqual(scopedTokens(text, 'constant.numeric').map(([word]) => word),
            ['4', '1', '8']);
    });

    test('scopes instantiated components without matching generic bounds', () => {
        const text = [
            'inst model_loader: bnn_model_loader #(BUS_WIDTH: WIDTH);',
            'inst /* instance */',
            "    bus /* colon */ : 'domain",
            '        Package /* namespace */ ::r#interface::<WIDTH>[2];',
            'bind Target::<8> /* arrow */',
            '    <- child:',
            '        Pkg::<Inner::<8>>::BoundChild;',
            'inst another: Pkg::<',
            '    Inner::<8>,',
            '>::SplitChild;',
            'module Top::<T:',
            '    inst Package::Proto> {}',
            'inst incomplete:',
            'module Next {}',
        ].join('\n');
        assert.deepEqual(scopedTokens(text, 'entity.name.type.module'), [
            ['bnn_model_loader', 'entity.name.type.module.veryl'],
            ['r#interface', 'entity.name.type.module.veryl'],
            ['BoundChild', 'entity.name.type.module.veryl'],
            ['SplitChild', 'entity.name.type.module.veryl'],
            ['Top', 'entity.name.type.module.veryl'],
            ['Next', 'entity.name.type.module.veryl'],
        ]);
        assert.deepEqual(scopedTokens(text, 'constant.language.clock-domain'), [
            ['domain', 'constant.language.clock-domain.veryl'],
        ]);
        assert.deepEqual(scopedTokens(text, 'punctuation.separator.namespace').map(([word]) => word),
            ['::', '::', '::', '::', '::', '::', '::', '::', '::', '::', '::']);
    });

    test('isolates embedded HDL and scopes Veryl interpolations and attributes', () => {
        const text = [
            '#[ifdef(Enabled)] #[doc("example")]',
            'embed (inline) sv',
            '{{{',
            '  module Hidden {};',
            '  assign bus = {{{1, 2}}, 3};',
            '  assign width = \\{Options::WIDTH\\};',
            '}}}',
            'module After { const WIDTH = 8; }',
        ].join('\n');
        assert.deepEqual(scopedTokens(text, 'entity.name.type.module'), [
            ['After', 'entity.name.type.module.veryl'],
        ]);
        assert.deepEqual(scopedTokens(text, 'entity.other.attribute-name').map(([word]) => word), [
            'ifdef', 'doc',
        ]);
        assert.deepEqual(scopedTokens(text, 'punctuation.separator.namespace').map(([word]) => word), [
            '::',
        ]);
        assert.deepEqual(scopedTokens(text, 'constant.numeric').map(([word]) => word), [
            '8',
        ]);
        assert.deepEqual(scopedTokens(text, 'constant.other.veryl'), [
            ['WIDTH', 'constant.other.veryl'],
        ]);
    });

    test('scopes dollar-prefixed identifiers', () => {
        const text = 'assign a = $clog2(WIDTH); inst w: $std::fifo; var t: $sv::Word;';
        assert.deepEqual(
            scopedTokens(text, 'variable.other.identifier').map(([word]) => word),
            ['a', '$clog2', 'WIDTH', 'w', '$std', 't', '$sv', 'Word'],
        );
        assert.deepEqual(scopedTokens(text, 'entity.name.type.module'), [
            ['fifo', 'entity.name.type.module.veryl'],
        ]);
    });
});
