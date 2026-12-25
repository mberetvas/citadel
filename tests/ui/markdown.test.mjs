// Run: node --test tests/ui/
import assert from "node:assert/strict";
import test from "node:test";
import "../../src/ui/assets/markdown.js";

const { render, newBudget, slugify } = globalThis.CitadelMarkdown;
const html = (md, opts) => render(md, opts).replace(/^<div class="md-prose">|<\/div>$/g, "");

test("a pipe table renders as a scrollable table with alignment", () => {
  const out = html("| Name | Count |\n|:---|---:|\n| `a` | 1 |\n| b \\| c | 2 |");
  assert.match(out, /<div class="md-table-wrap" tabindex="0" role="region" aria-label="Table: Name, Count"><table>/);
  assert.match(out, /<th scope="col">Name<\/th><th scope="col" class="md-right">Count<\/th>/);
  assert.match(out, /<td><code>a<\/code><\/td><td class="md-right">1<\/td>/);
  assert.match(out, /<td>b \| c<\/td>/);
});

test("a table right after a paragraph line still renders, short rows are padded", () => {
  const out = html("Intro:\n| A | B |\n| --- | --- |\n| 1 |\n\nAfter");
  assert.match(out, /<p>Intro:<\/p><div class="md-table-wrap"/);
  assert.match(out, /<td>1<\/td><td><\/td>/);
  assert.match(out, /<p>After<\/p>$/);
});

test("a pipe in prose is not a table", () => {
  assert.equal(html("use a | b here\nand more"), "<p>use a | b here and more</p>");
});

test("lists nest by indentation", () => {
  assert.equal(
    html("- a\n  - b\n  - c\n- d"),
    "<ul><li>a<ul><li>b</li><li>c</li></ul></li><li>d</li></ul>"
  );
});

test("numbering survives a code block and keeps its start", () => {
  const out = html("3. one\n\n   ```sh\n   ls\n   ```\n4. two");
  assert.match(out, /^<ol start="3"><li>/);
  assert.equal(out.match(/<ol/g).length, 1);
  assert.match(out, /<code>ls<\/code>/);
});

test("numbering goes on after an unindented code block", () => {
  const out = html("1. one\n\n```sh\nls\n```\n\n2. two");
  assert.match(out, /<ol start="2"><li>two<\/li><\/ol>$/);
});

test("tabs nest lists and survive in code", () => {
  assert.equal(html("- a\n\t- b"), "<ul><li>a<ul><li>b</li></ul></li></ul>");
  assert.match(html("```make\nall:\n\tcc x\n```"), /<code>all:\n\tcc x<\/code>/);
});

test("task list items show their state", () => {
  const out = html("- [x] done\n- [ ] open");
  assert.match(out, /<li class="md-task"><span role="img" aria-label="Done">☑<\/span> done/);
  assert.match(out, /aria-label="Open">☐<\/span> open/);
});

test("all six heading levels render below the page title", () => {
  assert.match(html("# T"), /^<h3 class="md-h1" data-level="1" data-md-slug="t">T<\/h3>$/);
  assert.match(html("###### Deep ##"), /^<h6 class="md-h6" data-level="6" data-md-slug="deep">Deep<\/h6>$/);
  assert.match(html("Title\n====="), /class="md-h1"/);
});

test("fences: tilde, longer fences, unclosed, HTML escaped", () => {
  assert.match(html("~~~\n<b>\n~~~"), /<code>&lt;b&gt;<\/code>/);
  assert.match(html("````md\n```\nx\n```\n````"), /<code>```\nx\n```<\/code>/);
  assert.match(html("```js\nlet a"), /<span>js<\/span>.*<code>let a<\/code>/s);
});

test("blockquotes hold nested blocks", () => {
  assert.equal(html("> a\n>\n> - b"), "<blockquote><p>a</p><ul><li>b</li></ul></blockquote>");
});

test("inline: emphasis, escapes, links with a title and parentheses", () => {
  assert.equal(html("**a *b* c** and ***d***"), "<p><strong>a <em>b</em> c</strong> and <em><strong>d</strong></em></p>");
  assert.equal(html("snake_case_name and \\_x\\_"), "<p>snake_case_name and _x_</p>");
  const out = html('[A `b`](https://e.org/w_(x) "T")');
  assert.match(out, /href="https:\/\/e\.org\/w_\(x\)"/);
  assert.match(out, />A <code>b<\/code><\/a>/);
});

test("images never load: they become a labelled link", () => {
  const out = html("![Flow](https://e.org/a.png)");
  assert.doesNotMatch(out, /<img/);
  assert.match(out, /<a [^>]*href="https:\/\/e\.org\/a\.png"[^>]*>Image: Flow<\/a>/);
});

test("relative links resolve against a web page, and stay text without one", () => {
  const baseUrl = "https://e.org/docs/guide";
  assert.match(html("[x](/api)", { baseUrl }), /href="https:\/\/e\.org\/api"/);
  assert.match(html("[x](next)", { baseUrl }), /href="https:\/\/e\.org\/docs\/next"/);
  assert.equal(html("[x](../b.md)"), '<p><span title="../b.md">x</span></p>');
});

test("a relative link the caller can resolve opens that Page", () => {
  const resolveLink = (url) => (url === "../b.md#part" ? "#browser?page=7&at=part" : "");
  assert.equal(html("[x](../b.md#part)", { resolveLink }), '<p><a href="#browser?page=7&amp;at=part">x</a></p>');
  assert.match(html("[x](gone.md)", { resolveLink }), /<span title="gone.md">x<\/span>/);
});

test("reference links resolve and their definitions disappear", () => {
  const out = html("See [the *guide*][G] and [g].\n\n[g]: https://e.org/g 'Guide'\n");
  assert.equal(out.match(/href="https:\/\/e\.org\/g"/g).length, 2);
  assert.doesNotMatch(out, /Guide'/);
  assert.equal(html("an [ordinary] note[^1]"), "<p>an [ordinary] note[^1]</p>");
  assert.match(html("```\n[g]: https://e.org\n```"), /\[g\]: https/);
});

test("indented code keeps its lines", () => {
  assert.match(html("Text:\n\n    def f():\n        return 1\n\nEnd"), /<code>def f\(\):\n    return 1<\/code>.*<p>End<\/p>$/s);
  assert.equal(html("a wrapped\n    line"), "<p>a wrapped line</p>");
});

test("a year at the start of a wrapped line is not a list", () => {
  assert.equal(html("released in\n2024. A good year."), "<p>released in 2024. A good year.</p>");
  assert.match(html("Steps:\n1. one\n2. two"), /<p>Steps:<\/p><ol><li>one<\/li><li>two<\/li><\/ol>/);
});

test("a table that would explode is cut, not padded", () => {
  const start = performance.now();
  const wide = `${"|a".repeat(2000)}|\n${"|-".repeat(2000)}|\n${"|\n".repeat(4000)}`;
  assert.ok(render(wide).length < 1_000_000);
  const long = `|a|b|\n|-|-|\n${"|1|2|\n".repeat(30000)}`;
  const out = render(long);
  assert.match(out, /more rows as text/);
  assert.ok(performance.now() - start < 1500);
});

test("one budget holds for all tables and references of a Page", () => {
  const table = `${"|a".repeat(70)}|\n${"|-".repeat(70)}|\n${"|\n".repeat(150)}\n`;
  assert.ok(render(table.repeat(200)).length < 2_000_000);
  const budget = newBudget();
  const total = Array.from({ length: 200 }, () => render(table, { budget }).length).reduce((a, b) => a + b);
  assert.ok(total < 2_000_000);
  const url = `https://e.org/${"x".repeat(1900)}`;
  assert.ok(render(`[a]: ${url}\n\n${"[a] ".repeat(8000)}`).length < 2_000_000);
  // A definition that long is ordinary text, so only its own address is a link.
  assert.equal(render(`[a]: https://e.org/${"x".repeat(3000)}\n\n[a] [a]`).match(/href/g).length, 1);
});

test("an in-page link never touches the app's own hash routes", () => {
  const out = html("[x](#Some-Part)", { baseUrl: "https://e.org/" });
  assert.match(out, /<a href="#browser" data-md-anchor="some-part">x<\/a>/);
  assert.equal(slugify("Some `Part`!"), "some-part");
  assert.equal(slugify("A & B"), "a--b");
});

test("embedded HTML shows its text, code-like angle brackets stay", () => {
  assert.equal(
    html('<p align="center">\n  <img src="x.gif" alt="Logo &amp; name" width="9" />\n</p>'),
    "<p>Logo &amp; name</p>"
  );
  assert.equal(html("a<br/>b <kbd>K</kbd>"), "<p>a<br>b K</p>");
  assert.equal(html("a Vec<String> <!-- note -->"), "<p>a Vec&lt;String&gt; &lt;!-- note --&gt;</p>");
  assert.equal(html('<div class="x">\n</div>'), "");
  assert.equal(html("<table><tr><td>a</td><td>b</td></tr>\n<tr><td>c</td></tr></table>"), "<p>a b<br>c</p>");
  assert.match(html('<a href="https://e.org">[x](https://e.org/y)</a>'), /href="https:\/\/e\.org\/y"/);
});

test("entities show as their character and can never become markup", () => {
  assert.equal(html("a &amp; b &lt;b&gt; `&amp;`"), "<p>a &amp; b &lt;b&gt; <code>&amp;amp;</code></p>");
  assert.equal(html("&copy; &rarr; &#65; &#x1F600; &nope; &#0; &#x202E;"), "<p>© → A 😀 &amp;nope; &amp;#0; &amp;#x202E;</p>");
  assert.match(html("[x](https://e.org/?a=1&amp;b=2)"), /href="https:\/\/e\.org\/\?a=1&amp;b=2"/);
});

test("unsafe input stays inert", () => {
  const evil = [
    "[x](javascript:alert(1))", "[x](//evil.org)", "[x](/\\evil.org)", "[x](data:text/html,a)",
    "<img src=x onerror=alert(1)>", '[x](https://e.org/"onclick="a)', "\u0000TOK0\u0000 `<b>`",
    '# "><script>alert(1)</script>', "&lt;script&gt;alert(1)&lt;/script&gt;", '[x](java&#39;script:a)', "| <script> |\n|---|\n| <b onclick=a> |",
  ];
  for (const md of evil) {
    const out = render(md);
    assert.doesNotMatch(out, /<script|<img|<b[ >]|href="(javascript|data|\/)|" ?onclick=/i, md);
  }
  assert.match(html("[x](//evil.org)", { baseUrl: "https://e.org/" }), /href="https:\/\/evil\.org\/"/);
});

test("hostile nesting and long lines stay fast and bounded", () => {
  const start = performance.now();
  render(">".repeat(50000));
  render("- ".repeat(20000) + "x");
  render("[".repeat(100000));
  render("*".repeat(100000));
  render(Array.from({ length: 3000 }, (_, i) => " ".repeat(i % 200) + "- x").join("\n"));
  render("`".repeat(99999) + "a");
  render("<https://".repeat(20000));
  render("<p ".repeat(30000));
  render(`a${" ".repeat(80000)}b`);
  render(`# a${" ".repeat(80000)}b`);
  render(`# a${" #".repeat(40000)} b`);
  render(`# ${"#".repeat(80000)}x`);
  render(`[a](${" ".repeat(40000)}x y`);
  render(`a|b\n${" ".repeat(40000)}-x`);
  render(`${"a | b\n".repeat(3000)}`);
  render("[a]: b\n".repeat(5000) + "[a]".repeat(5000));
  assert.ok(performance.now() - start < 2000);
});

test("empty text gives an empty state", () => {
  assert.match(render("  \n"), /empty-state/);
});
