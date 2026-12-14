use std::{mem, sync::LazyLock};

use matrix_sdk::ruma::events::room::message::{
    FormattedBody, MessageFormat, sanitize::remove_plain_reply_fallback,
};
use ruma_html::{ElementData, Html, ListBehavior, NodeRef, SanitizerConfig};
use tern_sdk::ui::{self, Node, Span, Text};
use url::Url;

static SANITIZER: LazyLock<SanitizerConfig> = LazyLock::new(|| {
    SanitizerConfig::compat()
        .remove_reply_fallback()
        .remove_elements([
            "audio", "canvas", "embed", "iframe", "img", "math", "noscript", "object", "picture",
            "script", "style", "svg", "template", "textarea", "video",
        ])
        // The default Ruma check is case-sensitive. All emitted links go through safe_href.
        .allow_schemes([], ListBehavior::Override)
});

pub(crate) fn render<M>(key: &str, body: &str, formatted: Option<&FormattedBody>) -> Node<M> {
    let mut plain = body;
    if let Some(formatted) =
        formatted.filter(|html| html.format == MessageFormat::Html && !html.body.trim().is_empty())
    {
        let html = Html::parse(&formatted.body);
        // A leading mx-reply identifies a fallback even in message types whose plain body
        // the timeline SDK hasn't already stripped.
        if body.starts_with("> ")
            && html
                .children()
                .find(|node| {
                    node.as_element().is_some()
                        || node
                            .as_text()
                            .is_some_and(|text| !text.borrow().trim_matches(html_space).is_empty())
                })
                .and_then(|node| {
                    node.as_element()
                        .map(|el| el.name.local.as_ref() == "mx-reply")
                })
                == Some(true)
        {
            plain = remove_plain_reply_fallback(body);
        }
        html.sanitize_with(&SANITIZER);
        let blocks = render_blocks(html.children(), Inline::default());
        if !blocks.is_empty() {
            return ui::col()
                .key(key)
                .role("maternix.rich-text")
                .gap("xs")
                .children(blocks)
                .into();
        }
    }
    ui::text(plain).key(key).role("maternix.rich-text").into()
}

const BOLD: u8 = 1;
const ITALIC: u8 = 2;
const STRIKE: u8 = 4;
const CODE: u8 = 8;
const TITLE: u8 = 16;

#[derive(Clone, Copy, Default)]
struct Inline<'a> {
    style: u8,
    href: Option<&'a str>,
}

impl Inline<'_> {
    fn with(self, style: u8) -> Self {
        Self {
            style: self.style | style,
            ..self
        }
    }
}

struct Flow<M> {
    blocks: Vec<Node<M>>,
    spans: Vec<Span>,
    last_style: u8,
    line_started: bool,
    pending_space: bool,
}

impl<M> Flow<M> {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            spans: Vec::new(),
            last_style: 0,
            line_started: false,
            pending_space: false,
        }
    }

    fn matches_last(&self, inline: Inline<'_>) -> bool {
        self.last_style == inline.style
            && self
                .spans
                .last()
                .is_some_and(|span| span.href.as_deref() == inline.href)
    }

    fn append(&mut self, text: &str, inline: Inline<'_>) {
        if self.matches_last(inline) {
            self.spans.last_mut().unwrap().t.push_str(text);
            return;
        }

        let mut span = ui::span(text);
        if inline.style != 0 {
            let mut tokens = String::new();
            for (flag, token) in [
                (BOLD, "strong"),
                (ITALIC, "em"),
                (STRIKE, "del"),
                (CODE, "code"),
                (TITLE, "title"),
            ] {
                if inline.style & flag != 0 {
                    if !tokens.is_empty() {
                        tokens.push(' ');
                    }
                    tokens.push_str(token);
                }
            }
            span.s = Some(tokens);
        }
        span.href = inline.href.map(str::to_owned);
        self.spans.push(span);
        self.last_style = inline.style;
    }

    fn text(&mut self, text: &str, inline: Inline<'_>) {
        for part in text.split_inclusive(html_space) {
            let word = part.trim_end_matches(html_space);
            if !word.is_empty() {
                if mem::take(&mut self.pending_space) {
                    let space = if self.matches_last(inline) {
                        inline
                    } else {
                        Inline::default()
                    };
                    self.append(" ", space);
                }
                self.append(word, inline);
                self.line_started = true;
            }
            if self.line_started && word.len() != part.len() {
                self.pending_space = true;
            }
        }
    }

    fn line_break(&mut self) {
        self.append("\n", Inline::default());
        self.line_started = false;
        self.pending_space = false;
    }

    fn flush(&mut self, role: &str) {
        self.line_started = false;
        self.pending_space = false;
        if !self.spans.is_empty() {
            let text = Text::Spans(mem::take(&mut self.spans));
            self.blocks.push(ui::text(text).role(role).into());
        }
    }

    fn block(&mut self, node: Node<M>) {
        self.flush("maternix.rich-paragraph");
        self.blocks.push(node);
    }

    fn finish(mut self) -> Vec<Node<M>> {
        self.flush("maternix.rich-paragraph");
        self.blocks
    }

    fn visit(&mut self, node: NodeRef, inline: Inline<'_>) {
        let Some(element) = node.as_element() else {
            if let Some(text) = node.as_text() {
                self.text(&text.borrow(), inline);
            }
            return;
        };
        let tag = element.name.local.as_ref();
        let styled = match tag {
            "b" | "strong" => inline.with(BOLD),
            "i" | "em" => inline.with(ITALIC),
            "del" | "s" => inline.with(STRIKE),
            "code" => inline.with(CODE),
            "a" => {
                let href = attribute(element, "href", safe_href);
                self.visit_children(
                    node.children(),
                    Inline {
                        href: href.as_ref().map(Url::as_str),
                        ..inline
                    },
                );
                return;
            }
            "br" => {
                self.line_break();
                return;
            }
            "hr" => {
                self.block(ui::rule().role("maternix.rich-rule").into());
                return;
            }
            "p" | "div" | "summary" | "th" | "td" | "caption" | "li" => {
                self.flush("maternix.rich-paragraph");
                self.visit_children(node.children(), inline);
                self.flush("maternix.rich-paragraph");
                return;
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush("maternix.rich-paragraph");
                let style = if matches!(tag, "h1" | "h2") {
                    TITLE
                } else {
                    BOLD
                };
                self.visit_children(node.children(), inline.with(style));
                self.flush("maternix.rich-heading");
                return;
            }
            "pre" => {
                let mut source = String::new();
                append_code(&node, &mut source);
                if !source.is_empty() {
                    let mut block = ui::code(source).role("maternix.rich-code").wrap(true);
                    if let Some(language) = code_language(&node) {
                        block = block.lang(language);
                    }
                    self.block(block.into());
                }
                return;
            }
            "blockquote" => {
                let content = render_blocks(node.children(), inline);
                if !content.is_empty() {
                    self.block(marked_block("│", "maternix.rich-quote", content));
                }
                return;
            }
            "ol" | "ul" => {
                let start = (tag == "ol").then(|| {
                    attribute(element, "start", |value| value.trim().parse::<i64>().ok())
                        .unwrap_or(1)
                });
                let items = render_list(&node, inline, start);
                if !items.is_empty() {
                    self.block(
                        ui::col()
                            .role("maternix.rich-list")
                            .gap("xs")
                            .children(items)
                            .into(),
                    );
                }
                return;
            }
            _ => inline,
        };
        self.visit_children(node.children(), styled);
    }

    fn visit_children(&mut self, nodes: impl IntoIterator<Item = NodeRef>, inline: Inline<'_>) {
        for node in nodes {
            self.visit(node, inline);
        }
    }
}

fn html_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

fn render_blocks<M>(
    children: impl IntoIterator<Item = NodeRef>,
    inline: Inline<'_>,
) -> Vec<Node<M>> {
    let mut flow = Flow::new();
    flow.visit_children(children, inline);
    flow.finish()
}

fn render_list<M>(node: &NodeRef, inline: Inline<'_>, mut number: Option<i64>) -> Vec<Node<M>> {
    let mut flow = Flow::new();
    for child in node.children() {
        if !child
            .as_element()
            .is_some_and(|el| el.name.local.as_ref() == "li")
        {
            flow.visit(child, inline);
            continue;
        }
        let blocks = render_blocks(child.children(), inline);
        if !blocks.is_empty() {
            let label = match number {
                Some(n) => format!("{n}."),
                None => "•".to_owned(),
            };
            flow.block(marked_block(label, "maternix.rich-list-item", blocks));
        }
        if let Some(number) = &mut number {
            *number = number.saturating_add(1);
        }
    }
    flow.finish()
}

fn marked_block<M>(marker: impl Into<String>, role: &str, content: Vec<Node<M>>) -> Node<M> {
    ui::row()
        .role(role)
        .align("start")
        .gap("sm")
        .child(
            ui::text(Text::Spans(vec![ui::span(marker).style("muted")]))
                .key("marker")
                .shrink(0.0),
        )
        .child(
            ui::col()
                .key("content")
                .grow(1.0)
                .gap("xs")
                .children(content),
        )
        .into()
}

fn append_code(node: &NodeRef, source: &mut String) {
    if let Some(text) = node.as_text() {
        source.push_str(&text.borrow());
    } else if node
        .as_element()
        .is_some_and(|el| el.name.local.as_ref() == "br")
    {
        source.push('\n');
    } else {
        for child in node.children() {
            append_code(&child, source);
        }
    }
}

fn code_language(node: &NodeRef) -> Option<String> {
    node.children().find_map(|child| {
        let el = child.as_element()?;
        if el.name.local.as_ref() != "code" {
            return None;
        }
        attribute(el, "class", |value| {
            value.split_ascii_whitespace().find_map(|class| {
                let lang = class.strip_prefix("language-")?;
                (!lang.is_empty()
                    && lang.len() <= 32
                    && lang
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || b"_+.#-".contains(&ch)))
                .then(|| lang.to_owned())
            })
        })
    })
}

fn attribute<T>(
    element: &ElementData,
    name: &str,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Option<T> {
    let attrs = element.attrs.borrow();
    let attr = attrs
        .iter()
        .find(|attr| attr.name.local.as_ref() == name && attr.name.ns.as_ref().is_empty())?;
    parse(&attr.value)
}

fn safe_href(href: &str) -> Option<Url> {
    let url = Url::parse(href).ok()?;
    match url.scheme() {
        "http" | "https" if url.has_host() => Some(url),
        "matrix" | "mailto" if !url.path().is_empty() => Some(url),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn render_html(body: &str, html: &str) -> Node<()> {
        render("message", body, Some(&FormattedBody::html(html)))
    }

    fn leaves(node: &Node<()>) -> Vec<&Node<()>> {
        if node.child_nodes().is_empty() {
            vec![node]
        } else {
            node.child_nodes().iter().flat_map(leaves).collect()
        }
    }

    fn spans(node: &Node<()>) -> &[Value] {
        node.props()["spans"].as_array().unwrap()
    }

    fn leaf_text(node: &Node<()>) -> String {
        if let Some(text) = node.props().get("text").and_then(Value::as_str) {
            text.to_owned()
        } else {
            spans(node)
                .iter()
                .map(|span| span["t"].as_str().unwrap())
                .collect()
        }
    }

    #[test]
    fn chat_unusable_formatted_body_keeps_literal_text() {
        let unknown = serde_json::from_value(json!({
            "format": "m.example.unknown",
            "formatted_body": "<b>discard me</b>"
        }))
        .unwrap();
        let empty = FormattedBody::html("<span> \n </span>");
        let body = "> <@someone:example.org> a real quote\n\n[notes](./notes.md) $x$ **literal**";
        for formatted in [None, Some(&unknown), Some(&empty)] {
            let node = render::<()>("caption", body, formatted);
            assert_eq!(node.kind(), "text");
            assert_eq!(node.props()["key"], "caption");
            assert_eq!(node.props()["text"], body);
            assert!(!node.props().contains_key("spans"));
        }
    }

    #[test]
    fn chat_html_inline_styles_and_whitespace_survive_span_boundaries() {
        let node = render_html(
            "unused",
            " <p>Hi  <strong>bold <em>and&nbsp;italic</em></strong>   <strike>old</strike>\
             <br>\n  <code>foo()</code> after  </p><p> second  paragraph </p>",
        );
        let blocks = leaves(&node);
        assert_eq!(node.props()["key"], "message");
        assert_eq!(
            blocks
                .iter()
                .map(|node| leaf_text(node))
                .collect::<Vec<_>>(),
            [
                "Hi bold and\u{a0}italic old\nfoo() after",
                "second paragraph"
            ]
        );
        let styles = spans(blocks[0])
            .iter()
            .filter_map(|span| Some((span["t"].as_str()?, span["s"].as_str()?)))
            .collect::<Vec<_>>();
        assert_eq!(
            styles,
            [
                ("bold", "strong"),
                ("and\u{a0}italic", "strong em"),
                ("old", "del"),
                ("foo()", "code")
            ]
        );
    }

    #[test]
    fn chat_html_only_emits_explicit_safe_links_and_native_text() {
        let node = render_html(
            "unused",
            "<mx-reply><blockquote>old reply</blockquote></mx-reply>\
             <script>bad()</script><style>bad{}</style><iframe>bad frame</iframe>\
             <img src='https://example.org/track' alt='tracker'><video>bad media</video>\
             <a href='HTTPS://example.org/?a=1&amp;b=2'>web</a> \
             <a href='http://example.org/a'>http</a> \
             <a href='matrix:u/user:example.org'>user</a> \
             <a href='mailto:u@example.org'>mail</a> \
             <a href='file:///etc/hosts'>local</a> \
             <a href='jav&#x61;script:bad()'>script link</a> \
             <a href='//example.org'>relative host</a> \
             <a href='./notes.md'>relative file</a> \
             <a href='data:text/html,hi'>data</a> \
             <a href='https://%00'>malformed</a> \
             <span data-mx-maths='x'>$x$ [notes](./notes.md)</span>",
        );
        let blocks = leaves(&node);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind(), "text");
        assert_eq!(
            leaf_text(blocks[0]),
            "web http user mail local script link relative host relative file data malformed $x$ [notes](./notes.md)"
        );
        let links = spans(blocks[0])
            .iter()
            .filter_map(|span| Some((span["t"].as_str()?, span["href"].as_str()?)))
            .collect::<Vec<_>>();
        assert_eq!(
            links,
            [
                ("web", "https://example.org/?a=1&b=2"),
                ("http", "http://example.org/a"),
                ("user", "matrix:u/user:example.org"),
                ("mail", "mailto:u@example.org"),
            ]
        );
    }

    #[test]
    fn chat_reply_only_html_never_restores_the_plain_reply_fallback() {
        let node = render_html(
            "> <@sender:example.org> old reply\n\nnew reply",
            "<mx-reply><blockquote>old reply</blockquote></mx-reply>",
        );
        assert_eq!(node.props()["text"], "new reply");
    }

    #[test]
    fn chat_html_blocks_keep_nested_markers_and_literal_code() {
        let node = render_html(
            "unused",
            "<h2>Outline</h2><blockquote><p>Quoted</p>\
             <ol start='4'><li>First<ul><li>Nested</li></ul></li><li>Second</li></ol>\
             </blockquote><pre><code class='language-rust'>   a &lt; b\n\n  $x$\n</code></pre>",
        );
        let blocks = leaves(&node);
        assert_eq!(
            blocks
                .iter()
                .map(|node| leaf_text(node))
                .collect::<Vec<_>>(),
            [
                "Outline",
                "│",
                "Quoted",
                "4.",
                "First",
                "•",
                "Nested",
                "5.",
                "Second",
                "   a < b\n\n  $x$\n"
            ]
        );
        assert_eq!(spans(blocks[0])[0]["s"], "title");
        let code = blocks.last().unwrap();
        assert_eq!(code.kind(), "code");
        assert_eq!(code.props()["lang"], "rust");
    }
}
