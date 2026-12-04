//! Behaviour of the template language through the public API.

use sutegi_json::Json;
use sutegi_template::{Template, Templates};

fn ctx(pairs: Vec<(&str, Json)>) -> Json {
    Json::obj(pairs)
}

fn render(src: &str, c: &Json) -> String {
    Template::compile(src).unwrap().render(c).unwrap()
}

#[test]
fn interpolation_escapes_by_default() {
    let c = ctx(vec![("name", Json::str("<b>Eneko & co</b>"))]);
    assert_eq!(
        render("Hi {{ name }}!", &c),
        "Hi &lt;b&gt;Eneko &amp; co&lt;/b&gt;!"
    );
    assert_eq!(render("Hi {!! name !!}!", &c), "Hi <b>Eneko & co</b>!");
}

#[test]
fn dot_paths_and_missing_values() {
    let c = ctx(vec![(
        "user",
        Json::obj(vec![("name", Json::str("Vera")), ("age", Json::int(30))]),
    )]);
    assert_eq!(
        render("{{ user.name }} is {{ user.age }}", &c),
        "Vera is 30"
    );
    assert_eq!(render("[{{ user.missing.deep }}]", &c), "[]");
    assert_eq!(render("[{{ ghost }}]", &c), "[]");
}

#[test]
fn filters_apply_in_order() {
    let c = ctx(vec![("name", Json::str("  kaixo  "))]);
    assert_eq!(render("{{ name | trim | upper }}", &c), "KAIXO");
    assert_eq!(render("{{ name | trim | lower }}", &c), "kaixo");
    assert_eq!(render("{{ name | upper }}", &c), "  KAIXO  ");
    // Escaping happens after filters.
    let c2 = ctx(vec![("tag", Json::str("<b>ok</b>"))]);
    assert_eq!(render("{{ tag | upper }}", &c2), "&lt;B&gt;OK&lt;/B&gt;");
}

#[test]
fn default_filter_materializes_missing_and_null() {
    let c = ctx(vec![("here", Json::str("yes")), ("nil", Json::Null)]);
    assert_eq!(render("[{{ gone | default(\"x\") }}]", &c), "[x]");
    assert_eq!(render("[{{ nil | default(\"x\") }}]", &c), "[x]");
    assert_eq!(render("[{{ here | default(\"x\") }}]", &c), "[yes]");
    // Chains keep working after the default.
    assert_eq!(render("{{ gone | default(\"hey\") | upper }}", &c), "HEY");
    // Quoted pipes inside the argument survive.
    assert_eq!(render("{{ gone | default(\"a|b\") }}", &c), "a|b");
}

#[test]
fn url_filter_percent_encodes() {
    let c = ctx(vec![("q", Json::str("a b&c=d"))]);
    assert_eq!(render("{{ q | url }}", &c), "a%20b%26c%3Dd");
    assert_eq!(render("{{ q | url | upper }}", &c), "A%20B%26C%3DD");
}

#[test]
fn if_else_and_negation() {
    let t = "@if(admin)yes@else no@endif";
    assert_eq!(render(t, &ctx(vec![("admin", Json::Bool(true))])), "yes");
    assert_eq!(render(t, &ctx(vec![("admin", Json::Bool(false))])), " no");
    assert_eq!(render(t, &ctx(vec![])), " no");
    assert_eq!(
        render("@if(!name)anon@endif", &ctx(vec![("name", Json::str(""))])),
        "anon"
    );
}

#[test]
fn comparisons_against_literals_and_paths() {
    let c = ctx(vec![
        ("count", Json::int(3)),
        ("plan", Json::str("pro")),
        ("name", Json::str("vera")),
        ("other", Json::str("vera")),
        ("admin", Json::Bool(true)),
    ]);
    let cases = [
        ("@if(count > 0)t@else f@endif", "t"),
        ("@if(count >= 3)t@else f@endif", "t"),
        ("@if(count < 2)t@else f@endif", " f"),
        ("@if(count == 3)t@else f@endif", "t"),
        ("@if(count != 3)t@else f@endif", " f"),
        ("@if(plan == \"pro\")t@else f@endif", "t"),
        ("@if(plan == 'pro')t@else f@endif", "t"),
        ("@if(name == other)t@else f@endif", "t"),
        ("@if(admin == true)t@else f@endif", "t"),
        ("@if(plan != \"free\")t@else f@endif", "t"),
        // Lexicographic string ordering.
        ("@if(name > \"v\")t@else f@endif", "t"),
        // Mixed types never order and only `!=` holds.
        ("@if(count > \"2\")t@else f@endif", " f"),
        ("@if(count == \"3\")t@else f@endif", " f"),
        ("@if(count != \"3\")t@else f@endif", "t"),
        // Negated comparison.
        ("@if(!(count == 3))t@else f@endif", " f"),
    ];
    for (src, expect) in cases {
        assert_eq!(render(src, &c), expect, "{src}");
    }
    // null == null, missing == null.
    assert_eq!(render("@if(gone == null)t@else f@endif", &ctx(vec![])), "t");
    assert_eq!(
        render(
            "@if(nil == null)t@else f@endif",
            &ctx(vec![("nil", Json::Null)])
        ),
        "t"
    );
    // Operators inside quoted literals are not parsed as comparisons.
    assert_eq!(render("@if(plan == \"a>b\")t@else f@endif", &c), " f");
}

#[test]
fn truthiness_rules() {
    for (v, expect) in [
        (Json::int(0), "f"),
        (Json::int(7), "t"),
        (Json::str(""), "f"),
        (Json::str("x"), "t"),
        (Json::arr(vec![]), "f"),
        (Json::arr(vec![Json::int(1)]), "t"),
        (Json::Null, "f"),
    ] {
        assert_eq!(
            render("@if(v)t@else f@endif", &ctx(vec![("v", v)])).trim(),
            expect
        );
    }
}

#[test]
fn foreach_with_loop_meta() {
    let c = ctx(vec![(
        "items",
        Json::arr(vec![Json::str("a"), Json::str("b"), Json::str("c")]),
    )]);
    assert_eq!(
        render(
            "@foreach(items as it){{ loop.index }}:{{ it }}@if(!loop.last), @endif@endforeach",
            &c
        ),
        "0:a, 1:b, 2:c"
    );
    // 1-based iteration joins the 0-based index.
    assert_eq!(
        render("@foreach(items as it){{ loop.iteration }}@endforeach", &c),
        "123"
    );
    // Nested loops restore outer scope.
    let c2 = ctx(vec![(
        "rows",
        Json::arr(vec![Json::arr(vec![Json::int(1), Json::int(2)])]),
    )]);
    assert_eq!(
        render(
            "@foreach(rows as r)@foreach(r as n){{ n }}@endforeach|{{ loop.first }}@endforeach",
            &c2
        ),
        "12|true"
    );
    // Missing collection renders nothing; scalars error.
    assert_eq!(render("@foreach(nope as x)x@endforeach", &ctx(vec![])), "");
    assert!(
        Template::compile("@foreach(v as x)x@endforeach")
            .unwrap()
            .render(&ctx(vec![("v", Json::int(3))]))
            .is_err()
    );
}

#[test]
fn includes_resolve_through_registry() {
    let mut ts = Templates::new();
    ts.add("button", "<a href=\"{{ url }}\">{{ label }}</a>")
        .unwrap();
    ts.add("page", "before @include(button) after").unwrap();
    let out = ts
        .render(
            "page",
            &ctx(vec![
                ("url", Json::str("https://x.test/?a=1&b=2")),
                ("label", Json::str("Go")),
            ]),
        )
        .unwrap();
    assert_eq!(
        out,
        "before <a href=\"https://x.test/?a=1&amp;b=2\">Go</a> after"
    );

    // Includes without a registry, and unknown names, error clearly.
    assert!(
        Template::compile("@include(x)")
            .unwrap()
            .render(&ctx(vec![]))
            .is_err()
    );
    assert!(ts.render("nope", &ctx(vec![])).is_err());
}

#[test]
fn registry_render_errors_carry_the_template_name() {
    let mut ts = Templates::new();
    ts.add("broken", "@foreach(v as x)x@endforeach").unwrap();
    let err = ts
        .render("broken", &ctx(vec![("v", Json::int(3))]))
        .unwrap_err()
        .to_string();
    assert!(err.contains("template broken"), "{err}");
}

#[test]
fn include_cycles_are_capped() {
    let mut ts = Templates::new();
    ts.add("a", "@include(b)").unwrap();
    ts.add("b", "@include(a)").unwrap();
    let err = ts.render("a", &ctx(vec![])).unwrap_err().to_string();
    assert!(err.contains("depth limit"));
}

#[test]
fn escapes_for_literals() {
    assert_eq!(render("a@@if b", &ctx(vec![])), "a@if b");
    assert_eq!(render("show @{{ name }}", &ctx(vec![])), "show {{ name }}");
    assert_eq!(
        render("email @example.com", &ctx(vec![])),
        "email @example.com"
    );
}

#[test]
fn whitespace_trim_markers() {
    // `{{-` eats the whitespace before the value…
    let c = ctx(vec![("x", Json::str("v"))]);
    assert_eq!(render("a\n\n{{- x }}", &c), "av");
    // …`-}}` eats the whitespace after it…
    assert_eq!(render("{{ x -}}\n  b", &c), "vb");
    // …and the raw form supports both (`{!!-` trims the preceding "\n").
    assert_eq!(render("a\n{!!- x -!!}\nb", &c), "avb");
    // Text-only templates are untouched by the markers elsewhere.
    assert_eq!(render("a {{- x }} b", &c), "av b");
}

#[test]
fn strict_mode_errors_on_missing_interpolation() {
    let t = Template::compile("[{{ here }}|{{ gone }}]").unwrap();
    let c = ctx(vec![("here", Json::str("y"))]);
    assert_eq!(t.render(&c).unwrap(), "[y|]");
    let err = t.render_strict(&c).unwrap_err().to_string();
    assert!(err.contains("missing value: gone"), "{err}");
    // A default filter covers the absence.
    let t2 = Template::compile("{{ gone | default(\"x\") }}").unwrap();
    assert_eq!(t2.render_strict(&c).unwrap(), "x");
    // Registry variant, with the name in the error.
    let mut ts = Templates::new();
    ts.add("page", "{{ gone }}").unwrap();
    let err = ts.render_strict("page", &c).unwrap_err().to_string();
    assert!(err.contains("template page"), "{err}");
    // Truthy @if and empty @foreach stay forgiving under strict.
    let t3 = Template::compile("@if(gone)t@else f@endif @foreach(none as x)x@endforeach").unwrap();
    assert_eq!(t3.render_strict(&c).unwrap(), " f ");
}

#[test]
fn compile_errors_carry_lines() {
    for (src, needle) in [
        ("a\nb {{ oops", "line 2"),
        ("{!! x", "unclosed"),
        ("@if(x) no end", "end of template"),
        ("@endif", "unexpected @endif"),
        ("x @foreach(items) y @endforeach", "items as item"),
        ("@if() y @endif", "needs a value path"),
        ("{{ }}", "empty interpolation"),
        ("{{ x | }}", "empty filter"),
        ("{{ x | frobnicate }}", "unknown filter"),
        ("{{ x | default }}", "default(\"…\")"),
        ("@if(a == )y@endif", "two operands"),
    ] {
        let err = Template::compile(src)
            .err()
            .or_else(|| {
                Template::compile(src)
                    .unwrap()
                    .render(&Json::obj(vec![]))
                    .err()
            })
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err.contains(needle), "{src:?} → {err:?}");
    }
}

#[test]
fn utf8_text_survives() {
    let c = ctx(vec![("who", Json::str("mundu"))]);
    assert_eq!(
        render("Kaixo {{ who }} — ¡güenas! 🚀", &c),
        "Kaixo mundu — ¡güenas! 🚀"
    );
}

fn registry(pairs: &[(&str, &str)]) -> Templates {
    let mut ts = Templates::new();
    for (name, src) in pairs {
        ts.add(name, src).unwrap();
    }
    ts
}

#[test]
fn extends_fills_yields_with_sections() {
    let ts = registry(&[
        (
            "layout",
            "<title>@yield(title, \"Untitled\")</title><main>@yield(content)</main>",
        ),
        (
            "page",
            "@extends(layout)\n@section(title, \"A & B\")\n@section(content)Hi {{ name }}@endsection\n",
        ),
        ("bare", "@extends(\"layout\")"),
    ]);
    ts.check().unwrap();
    let c = ctx(vec![("name", Json::str("Vera"))]);
    assert_eq!(
        ts.render("page", &c).unwrap(),
        "<title>A &amp; B</title><main>Hi Vera</main>"
    );
    // Unfilled yields fall back to their default, or to nothing.
    assert_eq!(
        ts.render("bare", &c).unwrap(),
        "<title>Untitled</title><main></main>"
    );
    // Strict rendering flags a yield nothing fills.
    let err = ts.render_strict("bare", &c).unwrap_err();
    assert!(err.to_string().contains("@yield(content)"), "{err}");
    assert_eq!(err.template(), Some("layout"));
}

#[test]
fn layouts_nest_and_parent_reaches_the_overridden_section() {
    let ts = registry(&[
        ("base", "[@yield(nav)|@yield(body)]"),
        (
            "app",
            "@extends(base)@section(nav)home@endsection@section(body)<app>@yield(content)</app>@endsection",
        ),
        (
            "page",
            "@extends(app)@section(nav)@parent > page@endsection@section(content)text@endsection",
        ),
    ]);
    ts.check().unwrap();
    assert_eq!(
        ts.render("page", &ctx(vec![])).unwrap(),
        "[home > page|<app>text</app>]"
    );
}

#[test]
fn layout_partials_can_yield_and_included_views_can_extend() {
    let ts = registry(&[
        ("layout", "<h>@include(header)</h>@yield(content)"),
        ("header", "@yield(title, \"-\")"),
        ("card-layout", "<card>@yield(body)</card>"),
        (
            "card",
            "@extends(card-layout)@section(body){{ name }}@endsection",
        ),
        (
            "page",
            "@extends(layout)@section(title)T@endsection@section(content)@include(card)@endsection",
        ),
    ]);
    ts.check().unwrap();
    assert_eq!(
        ts.render("page", &ctx(vec![("name", Json::str("n"))]))
            .unwrap(),
        "<h>T</h><card>n</card>"
    );
}

#[test]
fn layout_misuse_is_reported() {
    for (src, needle) in [
        ("@extends(l)\nstray text", "may only hold @section"),
        (
            "@extends(l)@if(x)@section(a)b@endsection@endif",
            "top level",
        ),
        ("@section(a)b@endsection", "without @extends"),
        (
            "@extends(l)@section(a)x@endsection@section(a)y@endsection",
            "duplicate",
        ),
        ("@extends(l)@extends(m)", "only once"),
        ("@parent", "outside a @section"),
        ("@extends(l)@section(a)x", "missing @endsection"),
        ("@yield()", "needs a template name"),
    ] {
        let err = Template::compile(src).unwrap_err().to_string();
        assert!(err.contains(needle), "{src:?} → {err}");
    }
    // A section that yields itself hits the depth limit instead of looping.
    let ts = registry(&[
        ("l", "@yield(a)"),
        ("p", "@extends(l)@section(a)@yield(a)@endsection"),
    ]);
    assert!(
        ts.render("p", &ctx(vec![]))
            .unwrap_err()
            .to_string()
            .contains("depth")
    );
    // Without a registry there is nothing to extend.
    let err = Template::compile("@extends(l)")
        .unwrap()
        .render(&ctx(vec![]));
    assert!(err.unwrap_err().to_string().contains("registry"));
}

#[test]
fn check_finds_unknown_names_and_layout_cycles() {
    let ts = registry(&[("page", "x\n@if(a)@include(missing)@endif")]);
    let err = ts.check().unwrap_err();
    assert_eq!(err.template(), Some("page"));
    assert_eq!(err.line(), Some(2));
    assert!(err.message().contains("unknown template missing"), "{err}");

    let ts = registry(&[("page", "@extends(nope)")]);
    assert!(
        ts.check()
            .unwrap_err()
            .to_string()
            .contains("unknown template nope")
    );

    let ts = registry(&[
        ("a", "@extends(b)"),
        ("b", "@extends(c)"),
        ("c", "@extends(a)"),
    ]);
    let err = ts.check().unwrap_err().to_string();
    assert!(err.contains("cycle: a → b → c → a"), "{err}");
    assert!(ts.render("a", &ctx(vec![])).is_err());
}

#[test]
fn render_errors_point_at_the_innermost_template_and_line() {
    let ts = registry(&[("row", "ok\n{{ gone }}"), ("page", "@include(row)")]);
    let err = ts.render_strict("page", &ctx(vec![])).unwrap_err();
    assert_eq!(err.template(), Some("row"));
    assert_eq!(err.line(), Some(2));
    assert_eq!(err.to_string(), "template row: line 2: missing value: gone");
    let s: String = err.into();
    assert!(s.starts_with("template row"));
}

#[test]
fn conditions_combine_with_and_or_not_and_parens() {
    let c = ctx(vec![
        ("a", Json::Bool(true)),
        ("b", Json::Bool(false)),
        ("n", Json::int(5)),
        ("plan", Json::str("pro")),
    ]);
    for (cond, expect) in [
        ("a && b", false),
        ("a || b", true),
        ("!a || !b", true),
        ("b || a && b", false),
        ("(b || a) && !b", true),
        ("n > 1 && n < 10", true),
        ("plan == \"pro\" && !(n >= 6)", true),
        ("plan == 'free' || n == 5", true),
        ("!(a && (b || n != 5))", true),
        ("true", true),
        ("0", false),
    ] {
        let out = render(&format!("@if({cond})t@else f@endif"), &c);
        assert_eq!(out == "t", expect, "{cond}");
    }
    for (cond, needle) in [
        ("a = b", "=="),
        ("a & b", "&&"),
        ("(a", "unclosed"),
        ("a b", "trailing"),
        ("a == \"x", "unclosed"),
        ("a..b", "invalid path"),
    ] {
        let err = Template::compile(&format!("@if({cond})t@endif"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "{cond} → {err}");
    }
}

#[test]
fn non_ascii_conditions_do_not_panic() {
    let c = ctx(vec![("ñame", Json::int(2)), ("izena", Json::str("ñandú"))]);
    assert_eq!(render("@if(ñame > 1)t@endif", &c), "t");
    assert_eq!(render("@if(izena == \"ñandú\")t@endif", &c), "t");
    assert_eq!(render("{{ izena | upper }}", &c), "ÑANDÚ");
}

#[test]
fn condition_operator_chains_are_bounded() {
    let long = vec!["a"; 1000].join(" && ");
    let err = Template::compile(&format!("@if({long})t@endif")).unwrap_err();
    assert!(err.to_string().contains("operators"), "{err}");
    let deep = format!("@if({}a{})t@endif", "(".repeat(500), ")".repeat(500));
    assert!(
        Template::compile(&deep)
            .unwrap_err()
            .to_string()
            .contains("nesting")
    );
    let nots = format!("@if({}a)t@endif", "!".repeat(500));
    assert!(Template::compile(&nots).is_err());
}

#[test]
fn elseif_and_unless() {
    let t = "@if(n > 10)big@elseif(n > 3)mid@elseif(n > 0)small@else none@endif";
    for (n, expect) in [(11, "big"), (5, "mid"), (1, "small"), (0, " none")] {
        assert_eq!(render(t, &ctx(vec![("n", Json::int(n))])), expect);
    }
    let u = "@unless(admin)guest@else admin@endunless";
    assert_eq!(render(u, &ctx(vec![])), "guest");
    assert_eq!(render(u, &ctx(vec![("admin", Json::Bool(true))])), " admin");
    assert!(Template::compile("@unless(a)x@endif").is_err());
    assert!(Template::compile("@if(a)x@else y@elseif(b)z@endif").is_err());
}

#[test]
fn forelse_renders_empty_branch() {
    let t = "@forelse(items as it){{ it }}@empty nothing@endforelse";
    assert_eq!(render(t, &ctx(vec![])), " nothing");
    assert_eq!(
        render(t, &ctx(vec![("items", Json::arr(vec![]))])),
        " nothing"
    );
    assert_eq!(
        render(
            t,
            &ctx(vec![("items", Json::arr(vec![Json::int(1), Json::int(2)]))])
        ),
        "12"
    );
}

#[test]
fn foreach_over_objects_and_with_keys() {
    let c = ctx(vec![
        (
            "prices",
            Json::obj(vec![("apple", Json::int(2)), ("pear", Json::int(3))]),
        ),
        ("tags", Json::arr(vec![Json::str("x"), Json::str("y")])),
    ]);
    assert_eq!(
        render(
            "@foreach(prices as fruit => p){{ fruit }}={{ p }};@endforeach",
            &c
        ),
        "apple=2;pear=3;"
    );
    assert_eq!(render("@foreach(prices as p){{ p }}@endforeach", &c), "23");
    assert_eq!(
        render("@foreach(tags as i => t){{ i }}{{ t }}@endforeach", &c),
        "0x1y"
    );
    assert!(Template::compile("@foreach(tags as a b)x@endforeach").is_err());
}

#[test]
fn loop_meta_fields() {
    let c = ctx(vec![(
        "rows",
        Json::arr(vec![
            Json::arr(vec![Json::int(1), Json::int(2)]),
            Json::arr(vec![Json::int(3)]),
        ]),
    )]);
    assert_eq!(
        render(
            "@foreach(rows as r){{ loop.iteration }}/{{ loop.count }} r{{ loop.remaining }}@if(loop.odd) odd@endif@foreach(r as n) d{{ loop.depth }}@endforeach;@endforeach",
            &c
        ),
        "1/2 r1 odd d2 d2;2/2 r0 d2;"
    );
    assert_eq!(
        render("@foreach(rows as r)@if(loop.even)E@endif@endforeach", &c),
        "E"
    );
}

#[test]
fn array_index_paths() {
    let c = ctx(vec![(
        "users",
        Json::arr(vec![Json::obj(vec![("name", Json::str("Ada"))])]),
    )]);
    assert_eq!(render("{{ users.0.name }}|{{ users.9.name }}", &c), "Ada|");
}

#[test]
fn comments_are_dropped() {
    let c = ctx(vec![("x", Json::str("v"))]);
    assert_eq!(render("a{{-- {{ x }} @if(\n --}}b{{ x }}", &c), "abv");
    assert!(
        Template::compile("{{-- open")
            .unwrap_err()
            .to_string()
            .contains("unclosed")
    );
}

#[test]
fn value_filters() {
    let c = ctx(vec![
        ("tags", Json::arr(vec![Json::str("a"), Json::str("<b>")])),
        ("word", Json::str("ñandú")),
        ("obj", Json::obj(vec![("k", Json::str("v\"q"))])),
    ]);
    assert_eq!(
        render(
            "{{ tags | length }}{{ word | length }}{{ obj | length }}",
            &c
        ),
        "251"
    );
    assert_eq!(render("{{ tags | join }}", &c), "a, &lt;b&gt;");
    assert_eq!(render("{{ tags | join(\" | \") }}", &c), "a | &lt;b&gt;");
    assert_eq!(render("{{ word | capitalize }}", &c), "Ñandú");
    assert_eq!(render("{!! obj | json !!}", &c), "{\"k\":\"v\\\"q\"}");
    assert_eq!(
        render("{{ obj | json }}", &c),
        "{&quot;k&quot;:&quot;v\\&quot;q&quot;}"
    );
    assert_eq!(render("{{ gone | default(\"-\") | length }}", &c), "1");
    for (src, needle) in [
        ("{{ x | upper(\"a\") }}", "takes no argument"),
        ("{{ x | join(\"a\" }}", "unclosed argument"),
        ("{{ x | default(y) }}", "must be a literal"),
    ] {
        let err = Template::compile(src).unwrap_err().to_string();
        assert!(err.contains(needle), "{src} → {err}");
    }
}

#[test]
fn templates_are_shareable_across_threads() {
    let ts = std::sync::Arc::new(registry(&[("t", "{{ n }}")]));
    std::thread::scope(|s| {
        for i in 0..4 {
            let ts = std::sync::Arc::clone(&ts);
            s.spawn(move || {
                let out = ts.render("t", &ctx(vec![("n", Json::int(i))])).unwrap();
                assert_eq!(out, i.to_string());
            });
        }
    });
}

#[test]
fn json_filter_output_is_script_safe() {
    let c = ctx(vec![(
        "data",
        Json::obj(vec![(
            "bio",
            Json::str("</script><script>alert(1)</script> & 'q' \u{2028}\u{2029}"),
        )]),
    )]);
    let out = render("<script>var d = {!! data | json !!};</script>", &c);
    assert_eq!(
        out,
        "<script>var d = {\"bio\":\"\\u003c/script\\u003e\\u003cscript\\u003ealert(1)\
         \\u003c/script\\u003e \\u0026 \\u0027q\\u0027 \\u2028\\u2029\"};</script>"
    );
    assert_eq!(out.matches("</script>").count(), 1);
}

#[test]
fn url_attributes_reject_dangerous_schemes() {
    let evil = [
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "  javascript:alert(1)",
        "java\tscript:alert(1)",
        "java\nscript:alert(1)",
        "data:text/html,<script>alert(1)</script>",
        "vbscript:msgbox(1)",
        ":alert(1)",
    ];
    for u in evil {
        let c = ctx(vec![("u", Json::str(u))]);
        for src in [
            "<a href=\"{{ u }}\">x</a>",
            "<a class=\"b\" HREF = '{{ u }}'>x</a>",
            "<img src={{ u }}>",
            "<form action=\"{{ u }}\"><button formaction=\"{{ u }}\">",
            "<svg><a xlink:href=\"{{ u }}\"></a></svg>",
            "<a href=\"@if(u){{ u }}@endif\">x</a>",
            "<a href=\"@if(nope)/x@else{{ u }}@endif\">x</a>",
            "<a href=\"{{ nope }}{{ u }}\">x</a>",
        ] {
            let out = render(src, &c);
            assert!(
                !out.to_lowercase().contains("script:"),
                "{src} / {u:?} → {out}"
            );
            assert!(!out.contains("data:"), "{src} / {u:?} → {out}");
            assert!(out.contains("about:invalid"), "{src} / {u:?} → {out}");
        }
    }
    let ok = [
        "https://x.test/a?b=1&c=2",
        "http://x.test",
        "mailto:a@b.test",
        "tel:+34600000000",
        "/relative/path",
        "relative",
        "?q=1",
        "#frag",
        "//cdn.test/x.png",
        "",
    ];
    for u in ok {
        let c = ctx(vec![("u", Json::str(u))]);
        let out = render("<a href=\"{{ u }}\">", &c);
        assert_eq!(
            out,
            format!("<a href=\"{}\">", sutegi_template::html_escape(u))
        );
    }
    // Only the scheme position is checked: a query value may hold a colon,
    // and text outside a URL attribute is just text.
    let c = ctx(vec![("u", Json::str("javascript:alert(1)"))]);
    assert_eq!(
        render("<a href=\"/s?q={{ u }}\" title=\"{{ u }}\">{{ u }}</a>", &c),
        "<a href=\"/s?q=javascript:alert(1)\" title=\"javascript:alert(1)\">javascript:alert(1)</a>"
    );
    assert_eq!(
        render("href=\"x\" {{ u }}", &c),
        "href=\"x\" javascript:alert(1)"
    );
    assert_eq!(render("{{ u | safe_url }}", &c), "about:invalid");
    assert_eq!(
        sutegi_template::sanitize_url("javascript:alert(1)"),
        "about:invalid"
    );
    assert!(sutegi_template::is_safe_url("https://x.test"));
}

#[test]
fn quoted_close_delimiters_do_not_end_an_interpolation() {
    let c = ctx(vec![]);
    assert_eq!(render("[{{ x | default(\"}}\") }}]", &c), "[}}]");
    assert_eq!(render("[{!! x | default('!!}') !!}]", &c), "[!!}]");
    assert_eq!(render("[{{- x | default(\"-}}\") -}} ]", &c), "[-}}]");
}

#[test]
fn exponential_section_fan_out_hits_the_render_budget() {
    let mut page = String::from("@extends(layout)");
    for i in 0..30 {
        page.push_str(&format!(
            "@section(s{i})@yield(s{n})@yield(s{n})@endsection",
            n = i + 1
        ));
    }
    page.push_str("@section(s30)x@endsection");
    let t = registry(&[("layout", "@yield(s0)"), ("page", &page)]);
    let err = t.render("page", &ctx(vec![])).unwrap_err().to_string();
    assert!(err.contains("budget"), "{err}");
}

#[test]
fn exponential_include_fan_out_hits_the_render_budget() {
    let mut pairs: Vec<(String, String)> = (0..30)
        .map(|i| {
            (
                format!("p{i}"),
                format!("@include(p{n})@include(p{n})", n = i + 1),
            )
        })
        .collect();
    pairs.push(("p30".to_string(), "leaf".to_string()));
    let mut t = Templates::new();
    for (name, src) in &pairs {
        t.add(name, src).unwrap();
    }
    let err = t.render("p0", &ctx(vec![])).unwrap_err().to_string();
    assert!(err.contains("budget"), "{err}");
}

#[test]
fn huge_output_hits_the_render_budget() {
    let big = Json::str("x".repeat(1 << 20));
    let items = Json::arr((0..64).map(Json::int).collect());
    let c = ctx(vec![("big", big), ("items", items)]);
    let err = Template::compile(
        "@foreach(items as a)@foreach(items as b){{ big }}@endforeach@endforeach",
    )
    .unwrap()
    .render(&c)
    .unwrap_err()
    .to_string();
    assert!(err.contains("budget"), "{err}");
}
