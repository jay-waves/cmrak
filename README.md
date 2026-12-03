# cmrak

A standalone Markdown-to-HTML compiler. cmrak renders math, highlighted code,
and Mermaid diagrams during compilation. The executable needs
neither Node.js nor a backend service at runtime.

## Install or update

Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/jay-waves/cmrak/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/jay-waves/cmrak/main/install.ps1 | iex
```

The installer replaces an existing `cmrak` on PATH and stops its running
processes. The default install directory is `~/.local/bin` on Linux or
`%LOCALAPPDATA%/Programs/cmrak` on Windows. Override it with `INSTALL_DIR`
(`$env:INSTALL_DIR` in PowerShell). On Linux, open a new terminal after installing.

## Compile

```sh
cmrak compile note.md
cmrak compile note.md output.html --root .
cmrak compile note.md --site-root _site
cmrak compile main.c main.html
cmrak svg charts/flow.mmd
```

The default output is a same-named `.html` file. `compile` may be omitted;
`-o` selects an output path. Run `cmrak --help` for all options.
Recognized code files are highlighted as literal text, without executing their
Markdown or HTML. Unknown extensions use Markdown parsing. HTML input requires
a different output path.

Standalone output embeds CSS, local images, and required math and diagram resources.
Its code font loads from jsDelivr, with local monospace fallbacks. Remote images
retain their URLs. Site mode writes paths such as
`_site/notes/topic.md/index.html`, copies attachments, and shares resources.
Deploy the entire site directory. Markdown links target corresponding HTML
paths but do not recursively compile other notes; links to supported code files
do compile those targets. CMrak skips `.typ` inputs and links to their expected
site pages without generating them. Use `--images embed` to embed site images.
Do not combine `--site-root` with an output path or `--standalone`.

Resource paths are relative to the input file and must stay within `--root`,
which defaults to the current directory. In site mode, leading `/` paths start
at that root. Failed compilation leaves existing output intact.

## Preview and fragments

```sh
cmrak serve note.md --root . --fragment L42
cmrak serve note.md --fragment section
cmrak serve --site-root _site --port 8765
cmrak stop
```

`serve INPUT` compiles and prints a URL on `127.0.0.1:8765`. Open that URL and
rerun the command after edits to refresh the preview. The server is shared with
ypst. Use compile options such as `--root` with `serve INPUT`, omitting output
paths, `--site-root`, and `--standalone`. After upgrading, run `cmrak stop` if an
older server is still running.

For existing HTML, open the URL printed by `serve --site-root`. The server runs
until Ctrl+C. After updating the files, rerun the command with the same directory
and port to refresh open tabs. Standalone HTML opened directly does not auto-reload.

Use `--fragment L42` to jump near source line 42 or `--fragment section` to jump
to a named heading. Source-line navigation requires JavaScript.

## Print and PDF

Use the browser's Print dialog to print or save as PDF. With JavaScript enabled,
collapsed sections expand and footnotes appear at the end. Chrome's Save as PDF
preserves the footnote links.

## Math and diagrams

Use `$…$` or `$$…$$` for math. Headings collapse and footnotes expand.
Mermaid tags must occupy their own Markdown block and include closing tags:

```html
<mermaid src="flow.mmd" caption="Flow"></mermaid>
```

Mermaid also supports inline tag bodies and fenced `mermaid` blocks.
Use `$$...$$` for TeX in supported diagram labels, such as
`A["$$x^2$$"]` in a flowchart. Expressions that cannot be typeset display
as source text.

## GitHub Actions

```yaml
steps:
  - uses: actions/checkout@v7
  - uses: jay-waves/cmrak@main
  - run: cmrak compile note.md output.html --root .
```

The action supports Linux and Windows x64 and needs GitHub CLI. It downloads
the latest rolling binary independently of the selected action revision.

See [CMRAK.md](CMRAK.md) for development and
[GLOSSARY.md](GLOSSARY.md) for naming conventions.
