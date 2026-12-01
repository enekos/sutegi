<!-- Generated from landing/src/Docs.svelte. Run: cd landing && pnpm docs:export -->

[← Responses & errors](responses.md) · [Documentation index](../README.md) · [Sessions & CSRF →](sessions.md)

# Templates

The `template` feature is a Blade-lite engine over `Json` contexts: `{{ escaped }}` and `{!! raw !!}` dot-path interpolation with `| upper`/`lower`/`trim`/`url`/`default("…")` filters, `@if`/`@else` over truthiness or comparisons (`@if(count > 0)`, `@if(plan == "pro")`), `@foreach … as …` (with `loop.index`/`iteration`/`first`/`last`), whitespace trimming with `{{- … -}}`, and `@include` for partials. Missing keys render empty by default; `render_strict` turns a missing interpolation into an error instead — the mode for tests.

```rust
let mut views = Templates::new();
views.add("row", "<li>{{ item.name }}@if(item.admin) *@endif</li>")?;
views.add("list", "<ul>@foreach(users as item)@include(row)@endforeach</ul>")?;

let html = views.render("list", &Json::obj(vec![
    ("users", Json::arr(vec![
        Json::obj(vec![("name", Json::str("Ada")), ("admin", Json::Bool(true))]),
    ])),
]))?;

// {{ }} escapes, {!! !!} does not; dot paths reach into nested objects.
// {{ name | upper }} — filters: upper, lower, trim, url, default("…").
// @if / @else with truthiness or comparisons (@if(count > 0), @if(plan == "pro")),
// @foreach … as … (with loop.index / loop.iteration / loop.first / loop.last),
// @include for partials, {{- … -}} trims whitespace around a value.
// Missing keys render empty — or use render_strict so a misspelled key is an
// error instead of invisible. Templates compile once to an AST and report
// line-numbered errors. The mail layer's themed HTML renders through this.
```

Templates compile once to an AST and report line-numbered errors. It also powers the themed HTML in the [mail layer](mail.md).

---

[← Responses & errors](responses.md) · [Documentation index](../README.md) · [Sessions & CSRF →](sessions.md)
