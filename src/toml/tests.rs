use super::*;
use std::fmt::Write;

/// Compact rendering of a value, to compare whole documents.
fn show(data: &Data) -> String {
    match data {
        Data::String(s) => format!("{s:?}"),
        Data::Integer(n) => n.to_string(),
        Data::Float(x) => format!("f{x:?}"),
        Data::Boolean(b) => b.to_string(),
        Data::Array(items) => {
            let items: Vec<_> = items.iter().map(|v| show(&v.data)).collect();
            format!("[{}]", items.join(","))
        }
        Data::Table(t) => table(t),
    }
}

fn table(t: &Table) -> String {
    let entries: Vec<_> = t
        .iter()
        .map(|e| format!("{}={}", e.key, show(&e.value.data)))
        .collect();
    format!("{{{}}}", entries.join(","))
}

#[track_caller]
fn check(input: &str, want: &str) {
    match parse(input) {
        Ok(t) => assert_eq!(table(&t), want, "input {input:?}"),
        Err(e) => panic!("{input:?}: {e}"),
    }
}

/// The value of `v = <literal>`.
#[track_caller]
fn one(literal: &str, want: &str) {
    check(&format!("v = {literal}"), &format!("{{v={want}}}"));
}

#[track_caller]
fn bad(input: &str) -> Error {
    match parse(input) {
        Ok(t) => panic!("{input:?} parsed as {}", table(&t)),
        Err(e) => e,
    }
}

#[test]
fn empty_documents() {
    for input in ["", "\n\r\n", "  # only a comment", "\u{feff}", "\t#\té\n"] {
        check(input, "{}");
    }
}

#[test]
fn keys() {
    check(
        "a = 1\nA-_9 = 2\n1234 = 3\n\"q k\" = 4\n'l\"k' = 5\n\"\" = 6\n\"\\u00e9\" = 7",
        "{a=1,A-_9=2,1234=3,q k=4,l\"k=5,=6,é=7}",
    );
    check(
        "a.b = 1\na . \"c\" . d = 2\n3.14 = 3",
        "{a={b=1,c={d=2}},3={14=3}}",
    );
}

#[test]
fn strings() {
    one(r#""a\b\t\n\f\r\"\\z""#, r#""a\u{8}\t\n\u{c}\r\"\\z""#);
    one(r#""\u0041\U0001F600 é	x""#, "\"A😀 é\\tx\"");
    one(r#"'C:\no\escape "x"'"#, r#""C:\\no\\escape \"x\"""#);
    one("\"\"", "\"\"");
    one("''", "\"\"");
}

#[test]
fn malformed_strings() {
    for input in [
        "\"abc",
        "'abc",
        "\"a\nb\"",
        "'a\r\nb'",
        r#""\x41""#,
        r#""\e""#,
        r#""\u12""#,
        r#""\uD800""#,
        r#""\U00110000""#,
        r#""\u+041""#,
        r#""\"#,
        "\"a\\\nb\"",
        "\"\u{0}\"",
        "'\u{7f}'",
        "\"a\rb\"",
    ] {
        bad(&format!("v = {input}"));
    }
}

#[test]
fn integers() {
    for (input, want) in [
        ("0", "0"),
        ("+0", "0"),
        ("-0", "0"),
        ("+99", "99"),
        ("-17", "-17"),
        ("1_000_000", "1000000"),
        ("9223372036854775807", "9223372036854775807"),
        ("-9223372036854775808", "-9223372036854775808"),
    ] {
        one(input, want);
    }
    for input in [
        "01",
        "-01",
        "1__0",
        "_1",
        "1_",
        "+_1",
        "+0x1",
        "0X1",
        "9223372036854775808",
        "-9223372036854775809",
        "++1",
        "+",
        "-",
        "1a",
        "1:2",
    ] {
        bad(&format!("v = {input}"));
    }
}

#[test]
fn floats_and_booleans() {
    for (input, want) in [
        ("1.0", "f1.0"),
        ("+3.14", "f3.14"),
        ("-0.01", "f-0.01"),
        ("5e+22", "f5e22"),
        ("1E06", "f1000000.0"),
        ("-2e-2", "f-0.02"),
        ("224_617.445_991", "f224617.445991"),
        ("-0.0", "f-0.0"),
        ("true", "true"),
        ("false", "false"),
    ] {
        one(input, want);
    }
    for input in [
        ".7", "7.", "3.e+20", "1.e1", "1._0", "1_.0", "1e_1", "1e", "1e+", "03.14", "1.2.3",
        "1e999", "Inf", "NaN", "True", "infinity", "yes",
    ] {
        bad(&format!("v = {input}"));
    }
}

#[test]
fn unsupported() {
    let strings = "multi-line strings are not supported";
    let tables = "arrays of tables are not supported";
    let dates = "dates and times are not supported";
    let radix = "hexadecimal, octal and binary integers are not supported";
    let special = "inf and nan are not supported";
    for (input, line, column, message) in [
        ("v = \"\"\"a\"\"\"", 1, 5, strings),
        ("v = '''\na'''", 1, 5, strings),
        ("\"\"\"k\"\"\" = 1", 1, 1, strings),
        ("['''k''']", 1, 2, strings),
        ("a = 1\n  [[x]]", 2, 3, tables),
        ("[[a.b]]", 1, 1, tables),
        ("v = 1979-05-27T07:32:00Z", 1, 5, dates),
        ("v = 1979-05-27 07:32:00", 1, 5, dates),
        ("v = [1979-05-27]", 1, 6, dates),
        ("\nv = 07:32:00", 2, 5, dates),
        ("v = 0xDEAD_beef", 1, 5, radix),
        ("v = 0o755", 1, 5, radix),
        ("v = 0b1101", 1, 5, radix),
        ("v = inf", 1, 5, special),
        ("v = +inf", 1, 5, special),
        ("v = -inf", 1, 5, special),
        ("v = nan", 1, 5, special),
        ("v = +nan", 1, 5, special),
        ("v = { a = -nan }", 1, 11, special),
    ] {
        let e = bad(input);
        assert_eq!(
            (e.pos, &*e.message),
            (Pos { line, column }, message),
            "{input:?}"
        );
    }
}

#[test]
fn arrays_and_inline_tables() {
    one("[]", "[]");
    one("[ 1, 'a', [true,], {}, ]", "[1,\"a\",[true],{}]");
    one("[\n # one\n 1 # two\n ,\r\n 2,\n # end\n]", "[1,2]");
    one("{ }", "{}");
    one("{ a = 1, b.c = 2, b.d = [\n3] }", "{a=1,b={c=2,d=[3]}}");
    for input in [
        "[1 2]",
        "[,]",
        "[1,,2]",
        "[1",
        "[",
        "{",
        "{a=1,}",
        "{,}",
        "{a=1 b=2}",
        "{a=1\n}",
        "{\na=1}",
        "{a}",
        "{a=1,a=2}",
        "{a={}, a.b=1}",
        "{a.b=1, a=2}",
        "{a=1, a.b=2}",
    ] {
        bad(&format!("v = {input}"));
    }
}

#[test]
fn tables() {
    check(
        "[a]\nx=1\n[ b . 'c' ] # comment\ny=2\n[b]\nz=3",
        "{a={x=1},b={c={y=2},z=3}}",
    );
    check("[x.y.z.w]\n[x]", "{x={y={z={w={}}}}}");
    check(
        "[fruit]\napple.color='r'\napple.taste.sweet=true\n[fruit.apple.texture]\nsmooth=true",
        "{fruit={apple={color=\"r\",taste={sweet=true},texture={smooth=true}}}}",
    );
    check("a.b=1\n[a.c]", "{a={b=1,c={}}}");
}

#[test]
fn redefinitions() {
    for input in [
        "a=1\na=2",
        "a=1\n\"a\"=2",
        "a=1\na.b=2",
        "a.b=1\na=2",
        "[a]\n[a]",
        "[a]\nb=1\n[a.b]",
        "a=1\n[a]",
        "a={}\n[a]",
        "a={}\n[a.b]",
        "a={b={}}\n[a.b.c]",
        "a={}\na.b=1",
        "a=[]\n[a]",
        "a=[{}]\n[a.b]",
        "a.b=1\n[a]",
        "[t]\na.b=1\n[t.a]",
        "[a.b]\n[a]\nb.c=1",
        "[a.b.c]\nz=1\n[a]\nb.c.t=1",
        "[a.b.c]\n[a]\nb.x=1\n[a.b]",
        "[x.a.b]\n[x]\na.c=1",
        "v={a.b=1}\n[v.a]",
        "v={a.b=1}\nv.a.c=2",
    ] {
        bad(input);
    }
}

#[test]
fn malformed_lines() {
    for input in [
        "a",
        "a=",
        "=1",
        "a 1",
        "a=1 b=2",
        "a=1,",
        ".a=1",
        "a.=1",
        "a..b=1",
        "é=1",
        "a=é",
        "[",
        "[]",
        "[a",
        "[a.]",
        "[a] x",
        "[a]]",
        "[ [a]]",
        "a=1\r",
        "a=1\rb=2",
        "\r",
        "# a\u{0}",
        "# a\r b",
        "# \u{7f}",
        "a=1 # \u{1}",
        "a\u{a0}=1",
        "a=1\u{c}",
        "a=1\n\u{feff}",
    ] {
        bad(input);
    }
}

#[test]
fn positions() {
    let t = parse("\u{feff}a = 1\r\n  \"é\" = [ 'ü', 2 ]\n[x]\n y.z = 3\n").unwrap();
    let at = |line, column| Pos { line, column };
    let entries: Vec<_> = t.iter().collect();
    assert_eq!((entries[0].pos, entries[0].value.pos), (at(1, 1), at(1, 5)));
    assert_eq!((entries[1].pos, entries[1].value.pos), (at(2, 3), at(2, 9)));
    let Some(Data::Array(items)) = t.get("é").map(|v| &v.data) else {
        panic!("not an array");
    };
    assert_eq!(items[1].pos, at(2, 16));
    let Some(Data::Table(x)) = t.get("x").map(|v| &v.data) else {
        panic!("not a table");
    };
    assert_eq!(t.get("x").map(|v| v.pos), Some(at(3, 1)));
    assert_eq!(x.iter().next().map(|e| e.pos), Some(at(4, 2)));
    assert_eq!((t.len(), t.is_empty()), (3, false));

    for (input, line, column) in [
        ("a = 1\nb = ?", 2, 5),
        ("\"é\" = 'ü' x", 1, 11),
        ("a = 1\r\n  a = 2", 2, 3),
        ("x = \"ab\\q\"", 1, 8),
        ("x = \"abc\ny", 1, 5),
        ("[a]\n[a]", 2, 2),
    ] {
        assert_eq!(bad(input).pos, at(line, column), "{input:?}");
    }
    assert_eq!(
        bad("a=1\na=2").to_string(),
        "line 2, column 1: duplicate key \"a\""
    );
}

#[test]
fn depth_is_limited() {
    let nest =
        |open: &str, close: &str, n: usize| format!("v = {}{}", open.repeat(n), close.repeat(n));
    assert!(parse(&nest("[", "]", MAX_DEPTH)).is_ok());
    bad(&nest("[", "]", MAX_DEPTH + 1));
    let dotted = |n: usize| vec!["a"; n].join(".");
    assert!(parse(&format!("{}=1", dotted(MAX_DEPTH))).is_ok());
    assert!(parse(&format!("[{}]", dotted(MAX_DEPTH))).is_ok());

    let deep = 200_000;
    for input in [
        format!("v={}", "[".repeat(deep)),
        format!("v={}", "{a=".repeat(deep)),
        format!("{}=1", dotted(deep)),
        format!("[{}]", dotted(deep)),
        format!("v={}1{}", "{a.a.a.a.a.a.a.a=".repeat(100), "}".repeat(100)),
        format!("[{}]\n{}=1", dotted(100), dotted(100)),
        format!("[{}]\nv={}", dotted(100), "[".repeat(100)),
    ] {
        assert_eq!(bad(&input).message, "nesting is too deep");
    }
}

#[test]
fn many_keys() {
    let mut input = String::new();
    for i in 0..100_000 {
        writeln!(input, "k{i} = {i}\nd.k{i} = 1").unwrap();
    }
    for i in 0..20_000 {
        writeln!(input, "[t{i}]").unwrap();
    }
    let t = parse(&input).unwrap();
    assert_eq!(t.len(), 100_000 + 1 + 20_000);
    let inline: Vec<_> = (0..100_000).map(|i| format!("k{i}=1")).collect();
    assert!(parse(&format!("v={{{}}}", inline.join(","))).is_ok());
}

#[test]
fn mutated_input_never_panics() {
    let seed = "\u{feff}# é\na.b = \"x\\u00e9\\n\" \n'c' = 'l' \n\
                e = [1_0, -2.5e+3, true, {f.g = []}]\r\n[h.i]\nj = -0\n[k]\nl = {}\n";
    parse(seed).unwrap();
    let pieces = [
        "\"", "'", "\"\"\"", "'''", "\\", "\\u", "[", "]", "{", "}", "=", ".", ",", "#", "\n",
        "\r", " ", "_", "+", "-", ":", "0", "9", "a", "e", "x", "é", "😀", "\u{0}", "\u{feff}",
        "1979-", "[[", "]]", "0x", "inf",
    ];
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let original: Vec<char> = seed.chars().collect();
    for round in 0..20_000 {
        let mut text = original.clone();
        for _ in 0..1 + random(8) {
            let i = random(text.len() + 1);
            let end = (i + 1 + random(6)).min(text.len());
            let piece = pieces[random(pieces.len())].chars();
            match random(4) {
                0 => drop(text.splice(i..i, piece)),
                1 => drop(text.drain(i..end)),
                2 => drop(text.splice(i..end, piece)),
                _ => {
                    let copy = text[i..end].to_vec();
                    let j = random(text.len() + 1);
                    drop(text.splice(j..j, copy));
                }
            }
        }
        // Also pure noise.
        if round % 4 == 0 {
            text = (0..random(64))
                .flat_map(|_| pieces[random(pieces.len())].chars())
                .collect();
        }
        let input: String = text.into_iter().collect();
        let _ = parse(&input);
    }
}
