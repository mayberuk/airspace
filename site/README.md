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
- `data/home.toml`: all the text of the home page. `[words]` holds the words outside the sections;
  `tools/stage.py` names its keys and refuses any other. The words the simulation writes as it runs
  stay in the scripts.
- `data/captures.toml`: captured terminal output and screenshots.

`{base_url}` in a data file stands for the public URL, which is set only in `zola.toml`.

## Tokens in page text

| Token | Result |
| --- | --- |
| `@cmd(id)` alone on a line | A shell code block |
| `@cmd(id)` in a sentence | Inline code |
| `@capture(id)` alone on a line | A figure with captured terminal output |
| `@shot(id)` alone on a line | A figure with a screenshot |
| `@include(id)` alone on a line | Shared Markdown from `content/shared/id.md` |
| `[text](page:gates#serial-lane)` | A link to a page by manifest id |

Wrap release-specific text in `@if-available(id other-id)` and `@endif` on their own lines.
It appears only when every listed command is available. An optional `@else` supplies fallback text.
An active reference to a planned command fails the build, including references in the home data.

Tokens inside code are left as written. Writing out an `aspc` subcommand in `content/` or
`home.toml` fails the build: add it to `data/commands.toml` and use `@cmd(id)`.

Highlighted code uses classes; the build writes `giallo-light.css` and `giallo-dark.css`, which no
template links yet.

## Styles

Plain files with no build step: `static/css/tokens.css` holds every colour and the shared sizes,
each colour written once as `light-dark(light, dark)`. `site.css` styles the documentation pages and
`home.css` the home page, which does not load `site.css`. The browser's `theme-color` in
`templates/head.html` repeats the two surface colours, because a meta tag cannot read a token.

## Scripts

`static/js/copy.js` adds copy buttons to commands on the documentation pages. The home page loads
three scripts, in this order:

| File | What it holds |
| --- | --- |
| `flight.js` | How a plane moves on and off the runway |
| `page.js` | The simulation, the theme switch, the drawings in the sections and the controls |
| `scene.js` | The clouds, the plane that follows the scroll and the airfield |

Every page is complete without its scripts. On the home page the words are in the HTML, and
`templates/partials/still-*.html` draws the pictures that stand in for the canvases.

`social/card.html` is the source of `static/social.png`. After changing it, take it again from the
repository root:

```sh
node site/captures/shot.mjs --url "file://$PWD/site/social/card.html" \
  --size 1200x630 --scale 1 --type png --out site/static/social.png
```

## Differences from DESIGN.md

`DESIGN.md` describes the dashboard. The site follows it, with these additions.

**Light theme.** The site follows the reader's system setting. The home page has a switch, whose
choice is kept in the browser and dropped again when it matches the system.

| Token | Light | Token | Light |
| --- | --- | --- | --- |
| ground | `#EEF3EC` | sage | `#3E6B50` |
| surface | `#F7FAF5` | sage-ink | `#F7FAF5` |
| raised | `#E3EBE1` | run | `#2C6E3A` |
| well | `#E6EDE4` | pass | `#3A6B36` |
| line | `#D3DDD1` | wait | `#7A5600` |
| line-2 | `#B5C4B5` | pre | `#8A4B1C` |
| ink | `#1E3326` | fail | `#A03A32` |
| ink-2 | `#3F5647` | cushion | `#22655E` |
| ink-3 | `#53695A` | idle | `#CFDACD` |
| log-dim | `#5A6E60` | | |

**Two fills for marks.** `mark-other` is work that is not the gate in the drawing: `#4C7A4A` dark,
`#86A98A` light, with a dot in both schemes. `mark-pass` is a passed mark: the pass colour in dark, and `#B7DDAE` with a pass
outline in light, where the text greens for running and passed look the same as areas.

**A reading scale.** The dashboard's sizes suit dense rows. The documentation pages use the same two
families.

| Role | Size | Weight | Line height |
| --- | --- | --- | --- |
| Section heading | 26 to 34 px | 600, -0.022em | 1.15 |
| Lead | 18 to 20 px | 400 | 1.5 |
| Item heading | 19 px | 600, -0.01em | 1.35 |
| Body | 17 px | 400 | 1.6 |
| Small | 15 px | 400 | 1.6 |
| Caption, button | 14 px | 400, 500 | 1.5, 1 |
| Command, log | 12 to 13 px mono | 400 | 1.6 |

Text columns stop at 35rem, about 70 characters. Only the free count uses tabular numerals.

**Home page.** It has its own display face, B612, its own drawings and its own reading scale; see
"The home page" in `DESIGN.md`. With reduced motion nothing on it moves by itself, and one button
pauses and resumes everything that does.
