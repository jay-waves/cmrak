use rquickjs::{CatchResultExt, Context, Function, Object, Runtime};
use std::cell::OnceCell;
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};

type FragmentKey = (String, String, String, usize);
type FragmentCache = RenderCache<FragmentKey, Option<String>>;
static SHARED_FRAGMENTS: OnceLock<Mutex<FragmentCache>> = OnceLock::new();
// One process-wide cache per result type. Evict the least recently used entry
// until both the byte budget and entry budget are satisfied.
struct RenderCache<K, V> {
    entries: VecDeque<(K, V, usize)>,
    bytes: usize,
}
impl<K: PartialEq, V> RenderCache<K, V> {
    fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            bytes: 0,
        }
    }
    fn get(&mut self, key: &K) -> Option<&V> {
        let position = self.entries.iter().position(|(k, _, _)| k == key)?;
        let entry = self.entries.remove(position)?;
        self.entries.push_back(entry);
        self.entries.back().map(|(_, value, _)| value)
    }
    fn insert(&mut self, key: K, value: V, size: usize) {
        const LIMIT: usize = 8 * 1024 * 1024;
        if size > LIMIT {
            return;
        }
        if let Some(position) = self.entries.iter().position(|(k, _, _)| k == &key) {
            self.bytes -= self.entries.remove(position).unwrap().2;
        }
        while self.bytes + size > LIMIT || self.entries.len() >= 256 {
            self.bytes -= self.entries.pop_front().unwrap().2;
        }
        self.bytes += size;
        self.entries.push_back((key, value, size));
    }
}

#[derive(Default)]
pub struct Engine(OnceCell<Result<Renderer, String>>);

struct Renderer {
    context: Context,
    _runtime: Runtime,
}

impl Renderer {
    fn new() -> Result<Self, String> {
        let runtime = Runtime::new().map_err(|e| e.to_string())?;
        runtime.set_memory_limit(256 * 1024 * 1024);
        runtime.set_max_stack_size(4 * 1024 * 1024);
        let context = Context::full(&runtime).map_err(|e| e.to_string())?;
        context.with(|ctx| {
            ctx.eval::<(), _>(include_str!("../generated/intl.js"))
                .and_then(|_| ctx.eval::<(), _>(include_str!("../generated/render.js")))
                .catch(&ctx)
                .map_err(|e| format!("cannot initialize embedded renderers: {e}"))
        })?;
        Ok(Self {
            context,
            _runtime: runtime,
        })
    }

    fn render(
        &self,
        kind: &str,
        source: &str,
        language: &str,
        index: usize,
    ) -> Result<Option<String>, String> {
        let (error, html) = self.context.with(|ctx| {
            let result = (|| -> rquickjs::Result<_> {
                let function: Function = ctx.globals().get("renderFragment")?;
                let result: Object = function.call((kind, source, language, index as u32))?;
                Ok((
                    result.get::<_, Option<String>>("error")?,
                    result.get::<_, Option<String>>("html")?,
                ))
            })();
            result
                .catch(&ctx)
                .map_err(|e| format!("embedded JavaScript execution failed: {e}"))
        })?;
        error.map_or(Ok(html), Err)
    }
}

impl Engine {
    pub fn render(
        &self,
        kind: &str,
        source: &str,
        language: &str,
        index: usize,
    ) -> Result<Option<String>, String> {
        let key = (
            kind.to_owned(),
            source.to_owned(),
            language.to_owned(),
            if kind == "diagram" { index } else { 0 },
        );
        let shared = SHARED_FRAGMENTS.get_or_init(|| Mutex::new(RenderCache::new()));
        if let Some(value) = shared.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Ok(value.clone());
        }
        let value = self
            .0
            .get_or_init(Renderer::new)
            .as_ref()
            .map_err(Clone::clone)?
            .render(kind, source, language, index)?;
        // Bound shared memory and avoid caching unusually large documents.
        {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            shared.insert(
                (
                    kind.to_owned(),
                    source.to_owned(),
                    language.to_owned(),
                    if kind == "diagram" { index } else { 0 },
                ),
                value.clone(),
                source.len() + language.len() + kind.len() + value.as_ref().map_or(0, String::len),
            );
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn intl_number_format_handles_grouping_and_rounding() {
        let renderer = Renderer::new().unwrap();
        renderer.context.with(|ctx| {
            let result: String = ctx.eval("new Intl.NumberFormat('en-US', {useGrouping: true, maximumFractionDigits: 2}).format(1234.567)").unwrap();
            assert_eq!(result, "1,234.57");
        });
    }
    #[test]
    fn shared_cache_reuses_fragments_across_engines() {
        let first = Engine::default();
        let second = Engine::default();
        let source = "\\operatorname{sharedcachetest}_{92731}";
        let expected = first.render("math", source, "", 1).unwrap();
        assert_eq!(second.render("math", source, "", 99).unwrap(), expected);
        assert!(second.0.get().is_none());
    }
    #[test]
    fn renderer_is_initialized_on_demand() {
        let engine = Engine::default();
        let temp = tempfile::tempdir().unwrap();
        let attachments = crate::document::Attachments::new(
            &temp.path().join("a.md"),
            &temp.path().join("a.html"),
            temp.path().to_owned(),
            crate::cli::Images::Reference,
            false,
        )
        .unwrap();
        let html =
            crate::document::render("# Hello\n\n```\n<plain>\n```", &engine, &attachments).unwrap();
        assert!(html.contains("&lt;plain&gt;"));
        assert!(engine.0.get().is_none());
        engine
            .render("math", "unique_{renderer_initialization_test}", "", 0)
            .unwrap();
        assert!(matches!(engine.0.get(), Some(Ok(_))));
    }

    #[test]
    fn real_renderers_work_without_dom_or_node() {
        let engine = Engine::default();
        assert!(
            engine
                .render("math", "x^2", "", 0)
                .unwrap()
                .unwrap()
                .contains("katex")
        );
        assert!(
            engine
                .render("code", "const x = 1;", "js", 0)
                .unwrap()
                .unwrap()
                .contains("hljs-keyword")
        );
        let svg = engine
            .render(
                "diagram",
                "flowchart LR\n accTitle: Example\n A[Start] --> B[End]",
                "",
                1,
            )
            .unwrap()
            .unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("diagram-1"));
        assert!(engine.render("math", "\\unknowncommand", "", 0).is_err());
        assert!(engine.render("diagram", "not a diagram", "", 0).is_err());
        assert_eq!(
            engine.render("code", "hi", "unknown-language", 0).unwrap(),
            None
        );
    }
}
