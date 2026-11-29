use std::path::PathBuf;

pub const HELP: &str = r#"cmrak — compile Markdown or source code to static HTML

Usage: cmrak [compile] [OPTIONS] INPUT [OUTPUT]
       cmrak svg INPUT [OUTPUT] [--root DIR]
       cmrak serve INPUT [--root DIR] [--fragment FRAGMENT]
       cmrak serve [--site-root DIR] [--port PORT]
       cmrak stop

Examples:
  cmrak compile note.md                      Write standalone note.html.
  cmrak compile docs/note.md --root docs --site-root _site
    Write _site/note.md/index.html and shared assets under _site/_shared/cmrak.
  cmrak svg charts/flow.mmd                   Write charts/flow.svg.
  cmrak serve note.md --fragment L42          Compile once and print a preview URL to stdout.
  cmrak serve --site-root _site               Serve existing files until Ctrl+C; URL on stderr.
  cmrak stop                                 Stop the shared background preview server.

Compile options:
  -o, --output PATH              Set OUTPUT instead of using a positional path.
      --root DIR                 Set the local attachment root (default: working directory).
      --site-root DIR            Derive output paths relative to --root. Omit OUTPUT.
      --standalone               Write standalone HTML (default without --site-root).
      --images reference|embed   Local images in site mode (default: reference).
      --allow-missing-images     Warn and continue when local images are missing.
      --title TEXT               Set the title (default: input filename).
      --color never|auto         Accepted for compatibility.
  -h, --help                     Show help.
  -V, --version                  Show version.

Compile and svg read files and write artifacts to disk, with empty stdout on
success. Commands take arguments and files, with no stdin input. Diagnostics go
to stderr. Exit status is 0 on success and 1 on failure.
Use cmrak serve --help or cmrak svg --help for details.
Repository and documentation: https://github.com/jay-waves/cmrak
"#;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Images {
    Reference,
    Embed,
}

#[derive(Debug, Clone)]
pub struct Args {
    pub site_root: Option<PathBuf>,
    pub input: PathBuf,
    pub output: PathBuf,
    pub root: Option<PathBuf>,
    pub images: Images,
    pub allow_missing_images: bool,
    pub standalone: bool,
    pub asset_dir: Option<PathBuf>,
    pub title: Option<String>,
}

pub fn parse(values: impl IntoIterator<Item = String>) -> Result<Option<Args>, String> {
    let mut values = values.into_iter().peekable();
    if values.peek().is_some_and(|s| s == "compile") {
        values.next();
    }
    let mut paths = Vec::new();
    let mut output = None;
    let mut root = None;
    let mut images = Images::Reference;
    let mut standalone = false;
    let mut allow_missing_images = false;
    let mut site_root = None;
    let mut asset_dir = None;
    let mut title = None;
    let mut positional = false;
    while let Some(value) = values.next() {
        if positional {
            paths.push(PathBuf::from(value));
            continue;
        }
        let (flag, inline) = value
            .split_once('=')
            .map_or((value.as_str(), None), |(a, b)| (a, Some(b)));
        let mut argument = || {
            inline
                .map(str::to_owned)
                .or_else(|| values.next())
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--" => positional = true,
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!(
                    "cmrak {} (commit {})",
                    env!("CARGO_PKG_VERSION"),
                    env!("CMRAK_BUILD_COMMIT")
                );
                return Ok(None);
            }
            "-o" | "--output" => output = Some(PathBuf::from(argument()?)),
            "--site-root" => site_root = Some(PathBuf::from(argument()?)),
            "--root" => root = Some(PathBuf::from(argument()?)),
            "--asset-dir" => asset_dir = Some(PathBuf::from(argument()?)),
            "--title" => title = Some(argument()?),
            "--allow-missing-images" if inline.is_none() => allow_missing_images = true,
            "--standalone" if inline.is_none() => standalone = true,
            "--color" => match argument()?.as_str() {
                "never" | "auto" => {}
                _ => return Err("--color must be never or auto".into()),
            },
            "--images" => {
                images = match argument()?.as_str() {
                    "reference" => Images::Reference,
                    "embed" => Images::Embed,
                    _ => return Err("--images must be reference or embed".into()),
                }
            }
            "--diagnostic-format" => {
                return Err("--diagnostic-format is no longer supported".into());
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            _ => paths.push(PathBuf::from(value)),
        }
    }
    if paths.is_empty() {
        return Err("missing input; use --help for usage".into());
    }
    if paths.len() > 2 || (paths.len() == 2 && output.is_some()) {
        return Err("provide one input and one output".into());
    }
    if site_root.is_some() && (paths.len() == 2 || output.is_some()) {
        return Err("--site-root determines output paths; omit OUTPUT and --output".into());
    }
    if asset_dir.is_some() {
        return Err("--asset-dir is no longer needed; use --site-root for shared resources".into());
    }
    let mut paths = paths.into_iter();
    let input = paths.next().unwrap();
    if standalone && site_root.is_some() {
        return Err("--standalone conflicts with --site-root".into());
    }
    let standalone = site_root.is_none();
    let output = output
        .or_else(|| paths.next())
        .unwrap_or_else(|| input.with_extension("html"));
    if output
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
    {
        return Err("compile to HTML, then save as PDF from the browser's Print dialog".into());
    }
    let output = if let Some(site) = &site_root {
        let root = dunce::canonicalize(root.as_deref().unwrap_or(std::path::Path::new(".")))
            .map_err(|e| e.to_string())?;
        let input_path = dunce::canonicalize(&input).map_err(|e| e.to_string())?;
        crate::site::page_path(
            &site.join(
                input_path
                    .strip_prefix(&root)
                    .map_err(|_| "input must be inside --root")?,
            ),
        )
    } else {
        output
    };
    Ok(Some(Args {
        allow_missing_images,
        site_root,
        input,
        output,
        root,
        images: if standalone { Images::Embed } else { images },
        standalone,
        asset_dir,
        title,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn image_modes() {
        let parse_args = |values: &[&str]| parse(values.iter().map(|value| (*value).to_owned()));
        assert_eq!(
            parse_args(&["a.md"]).unwrap().unwrap().images,
            Images::Embed
        );
        assert_eq!(
            parse_args(&["a.md", "--images=embed"])
                .unwrap()
                .unwrap()
                .images,
            Images::Embed
        );
        for values in [
            vec!["a.md", "--standalone", "--images=reference"],
            vec!["a.md", "--images=reference", "--standalone"],
        ] {
            assert_eq!(parse_args(&values).unwrap().unwrap().images, Images::Embed);
        }
        assert!(parse_args(&["a.md", "--images=copy"]).is_err());
    }

    #[test]
    fn parses_compile_arguments() {
        let args =
            parse(["compile", "a.md", "b.html", "--root=..", "--standalone"].map(String::from))
                .unwrap()
                .unwrap();
        assert_eq!(args.output, PathBuf::from("b.html"));
        assert_eq!(args.images, Images::Embed);
        assert!(parse(["a.md", "--diagnostic-format", "short"].map(String::from)).is_err());
        assert!(parse(["a.md", "b.html", "-o", "c.html"].map(String::from)).is_err());
        assert!(parse(["a.md", "b.PDF"].map(String::from)).is_err());
        assert!(parse(["a.md", "--pdf"].map(String::from)).is_err());
        assert!(parse(["watch", "a.md", "b.html"].map(String::from)).is_err());
    }
}
