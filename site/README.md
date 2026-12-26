# The airspace website

Zola renders the pages. `tools/stage.py` first assembles a temporary Zola root from this folder,
`docs/`, the dashboard's fonts and the icons; `tools/finish.py` then writes the Markdown copies and
the `llms` files. It needs Python 3.12 or later and `curl`. The first build downloads Zola 0.23.6
into `target/site-cache` and checks its SHA-256.

## Commands

| Command | Purpose |
| --- | --- |
| `sh site/build.sh OUT_DIR` | Build the whole site |
| `sh site/check.sh OUT_DIR` | Check a built site |
| `sh site/audit.sh OUT_DIR [ROUTE...]` | Measure pages in Chrome |
| `sh site/serve.sh PORT` | Preview at `http://127.0.0.1:PORT/airspace/` |
| `sh site/check-commands.sh ASPC [--released]` | Check the command data against a binary |
| `sh site/captures/capture.sh` | Re-take the captures |
| `python3 -B -m unittest discover -s site/tests` | Test the site's scripts |

`AIRSPACE_SITE_URL` replaces the public URL for a preview. `ZOLA=/path/to/zola` uses a local
0.23.6 binary. `AIRSPACE_SITE_CACHE` moves the download cache.

`build.sh` refuses an `OUT_DIR` that holds files it did not build, because Zola deletes the folder.

## Where things are

`manifest.toml` lists the pages in navigation order and owns their titles and descriptions. Page
text is in `content/`, without front matter; a `repo:` source is rendered from the repository.

The three data files:

- `data/commands.toml`: every command line the site shows.
- `data/home.toml`: all the text of the home page.
- `data/captures.toml`: captured terminal output and screenshots.

`{base_url}` in a data file stands for the public URL, which is set only in `zola.toml`.

## Tokens in page text

| Token | Result |
| --- | --- |
| `@cmd(id)` alone on a line | A shell code block |
| `@cmd(id)` in a sentence | Inline code |
| `@capture(id)` alone on a line | A figure with captured terminal output |
| `@shot(id)` alone on a line | A figure with a screenshot |
| `[text](page:gates#serial-lane)` | A link to a page by manifest id |

Tokens inside code are left as written. Writing out an `aspc` subcommand in `content/` or
`home.toml` fails the build: add it to `data/commands.toml` and use `@cmd(id)`.

Highlighted code uses classes; the build writes `giallo-light.css` and `giallo-dark.css`, which no
template links yet.
