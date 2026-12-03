<!-- Generated from landing/src/Docs.svelte. Run: cd landing && pnpm docs:export -->

[← Responses & errors](responses.md) · [Documentation index](../README.md) · [Sessions & CSRF →](sessions.md)

# Templates

The `template` feature is a Blade-lite engine over `Json` contexts: `{{ escaped }}` and `{!! raw !!}` dot-path interpolation with `| upper`/`lower`/`trim`/`capitalize`/`url`/`length`/`join`/`json`/`default("…")` filters; `@if`/`@elseif`/`@else` and `@unless` over truthiness, comparisons and `!`/`&&`/`||` (`@if(count > 0 && plan == "pro")`); `@foreach` over arrays and objects, with an optional key (`items as key => item`) and a `loop` variable; `@forelse`/`@empty`; `@include` for partials; and layouts with `@extends`, `@section`, `@yield` and `@parent`. Missing keys render empty by default; `render_strict` turns a missing value or an unfilled `@yield` into an error instead — the mode for tests. `Templates::check` verifies at startup that every `@include` and `@extends` resolves.

```rust
let mut views = Templates::new();
views.add("layout", "<title>@yield(title, "App")</title><main>@yield(content)</main>")?;
views.add("row", "<li>{{ item.name }}@if(item.admin && !item.locked) *@endif</li>")?;
views.add("list", r#"@extends(layout)
@section(title, "Users")
@section(content)
  <ul>@forelse(users as item)@include(row)@empty<li>Nobody yet</li>@endforelse</ul>
@endsection"#)?;
views.check()?; // every @include / @extends resolves, no layout cycles

let html = views.render("list", &Json::obj(vec![
    ("users", Json::arr(vec![
        Json::obj(vec![("name", Json::str("Ada")), ("admin", Json::Bool(true))]),
    ])),
]))?;

// {{ }} escapes, {!! !!} does not; dot paths reach into objects (users.0.name).
// Filters: upper, lower, trim, capitalize, url, length, join(", "), json, default("…").
// @if / @elseif / @else / @unless over truthiness, comparisons, !, && and ||.
// @foreach(items as item) or (items as key => item), objects included;
// @forelse … @empty; loop.index / iteration / count / remaining / first / last /
// even / odd / depth. @extends + @section / @yield / @parent for layouts,
// @include for partials, {{-- comments --}}, {{- … -}} trims whitespace.
// Missing keys render empty — or use render_strict so a misspelled key is an
// error instead of invisible. Errors carry the template name and line.
```

Templates compile once and render by reference into the context, so a large context is not copied. Errors are a `TemplateError` naming the template and line where the failure happened. It also powers the themed HTML in the [mail layer](mail.md).

---

[← Responses & errors](responses.md) · [Documentation index](../README.md) · [Sessions & CSRF →](sessions.md)
