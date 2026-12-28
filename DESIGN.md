---
name: airspace
description: "A calm radar room for one machine: the host drawn as a scope, every wait drawn as the resource it needs, every control teaching its command."
colors:
  ground: "#141B17"
  surface: "#19221D"
  raised: "#202B25"
  well: "#0F1512"
  line: "#2A3730"
  line-2: "#37473E"
  ink: "#DDF0D8"
  ink-2: "#A9BEAC"
  ink-3: "#8A9F90"
  log-dim: "#76897B"
  sage: "#A8D5A2"
  sage-ink: "#10190F"
  run: "#8FD08A"
  pass: "#B9E4B0"
  wait: "#E9CF8A"
  pre: "#E8B08C"
  fail: "#E08C84"
  cushion: "#86C3BA"
  idle: "#2C3C33"
typography:
  display:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "30px"
    fontWeight: 600
    lineHeight: 1
    letterSpacing: "-0.02em"
  headline:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "20px"
    fontWeight: 600
    lineHeight: 1.3
    letterSpacing: "-0.015em"
  title:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "14px"
    fontWeight: 600
    lineHeight: 1.45
  lede:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "28px"
    fontWeight: 600
    lineHeight: 1.1
  body:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.45
    fontFeature: "'tnum'"
  label:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "13px"
    fontWeight: 500
    lineHeight: 1
  caption:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "12.5px"
    fontWeight: 400
    lineHeight: 1.45
  axis:
    fontFamily: "Inter, system-ui, sans-serif"
    fontSize: "11.5px"
    fontWeight: 400
    lineHeight: 1.45
  mono:
    fontFamily: "JetBrains Mono, ui-monospace, SFMono-Regular, monospace"
    fontSize: "12.5px"
    fontWeight: 400
    lineHeight: 1.6
rounded:
  xs: "3px"
  sm: "6px"
  md: "8px"
  lg: "10px"
  xl: "12px"
spacing:
  xs: "6px"
  sm: "10px"
  md: "16px"
  lg: "22px"
components:
  button-default:
    backgroundColor: "transparent"
    textColor: "{colors.ink}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "7px 11px"
  button-default-hover:
    backgroundColor: "{colors.raised}"
  button-primary:
    backgroundColor: "{colors.sage}"
    textColor: "{colors.sage-ink}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "7px 11px"
  button-quiet:
    backgroundColor: "transparent"
    textColor: "{colors.ink-3}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "7px 8px"
  button-disabled:
    backgroundColor: "transparent"
    textColor: "{colors.ink-3}"
    typography: "{typography.label}"
    rounded: "{rounded.md}"
    padding: "7px 11px"
  panel:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.ink}"
    rounded: "{rounded.xl}"
    padding: "{spacing.md}"
  header-bar:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.ink}"
    padding: "12px 16px"
  tab:
    backgroundColor: "transparent"
    textColor: "{colors.ink-2}"
    rounded: "7px"
    padding: "6px 10px"
  tab-current:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.ink}"
  segmented-option:
    backgroundColor: "transparent"
    textColor: "{colors.ink-2}"
    rounded: "{rounded.sm}"
    padding: "6px 10px"
  segmented-option-pressed:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.ink}"
  echo-bar:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.ink-3}"
    typography: "{typography.caption}"
    padding: "10px 16px"
  echo-command:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.ink}"
    typography: "{typography.mono}"
    rounded: "{rounded.sm}"
    padding: "3px 8px"
  log-well:
    backgroundColor: "{colors.well}"
    textColor: "{colors.ink-2}"
    typography: "{typography.mono}"
    rounded: "{rounded.lg}"
    padding: "12px 14px"
---

# Design System: airspace

## Overview

**Creative North Star: "The Calm Radar Room"**

airspace is one machine seen from above. The host is drawn as a scope: thirty-two segments, one per processor thread, with a slow sweep passing over them. Everything else on the page is hairline rows of short labels, counts and small marks on a deep green-grey ground. The mood is quiet attention, closer to a harbour-master's desk than to a monitoring wall. Nothing glows, nothing is neon, and no surface is pure black; the product is read for long stretches, often on a phone over a remote connection, and must stay easy on the eye.

Three beliefs shape every screen. The host is a place, so it is drawn as one rather than summarised in tiles. Every wait shows the resource it needs as pips (filled for free, amber outline for missing) and when it should clear, so no screen asks a person to decode a status code or read a paragraph. Show, don't tell: if a mark, count or bar can carry it, no sentence does. Every control shows the command it stands for, so the dashboard teaches the command line and agents and people do the same things by the same path. Pastel sage is the only accent; state is carried by a small family of soft pastels, mostly as colour on text, icons and thin bars, almost never as filled backgrounds.

The identity (the scope icon, the sage and green-grey pairing, the sans wordmark) was pinned by the owner on 2026-12-11 and is recorded here as built, not re-decided. Dark is the only built theme; a light variant is defined on the identity sheet but no screen implements it.

**Key Characteristics:**
- Deep green-grey ground with tonal layers (ground, surface, raised) separated by one-pixel hairlines; no pure black, no neon, no glow.
- One accent (pastel sage). State is a pastel family: green running, pale green passed, amber waiting, apricot preempted, coral failed, teal memory.
- One sans family for everything; monospace only for ids, paths, logs, commands and configuration text.
- Hairline rows, not cards. One level of container (the panel), never a card inside a card.
- A segmented host scope is the focal object; an echo bar at the foot of each screen shows the command behind the focused control.
- Motion is rare and meaningful: the scope sweep and one ping when a gate passes. The header mark is still.
- Each setting lives in one place, and a row shows its controls only on hover or keyboard focus.

## Colors

A deep green-grey room lit by one pastel sage, with soft state colours that read as signal rather than decoration. The product also runs in a terminal and a status bar; the same state family maps onto terminal colour indices (see Named Rules).

### Primary
- **Pastel Sage** (#A8D5A2): the only accent. Focus ring, primary button fill, current-tab underline, the "next up" and held-thread marks, the outline of threads kept or held, the scope sweep, the header mark rim. Its rarity is the point.
- **Sage Ink** (#10190F): text on a sage fill; nowhere else.

### Secondary (state colours)
- **Running Green** (#8FD08A): work in progress; busy threads in the scope, the running icon, the running cell of a progress strip, the in-use area on the history chart.
- **Pale Green Passed** (#B9E4B0): a finished pass; the passed check, passed strips and timeline bars, quoted values in configuration text, and the time-saved phrase on a passing gate.
- **Waiting Amber** (#E9CF8A): a wait and its reason; the missing-resource pip and estimate of every wait, the memory-margin tick, the waiting-added bars, lint notes.
- **Preempted Apricot** (#E8B08C): work that was paused to make room.
- **Failed Coral** (#E08C84): a failure; the failed strip cell, failed timeline bar, failing log lines, and the hover colour of a destructive quiet button.
- **Memory Teal** (#86C3BA): memory. The used-memory arc on the scope and the recorded-days bar.
- **Idle Track** (#2C3C33): a thread or track with nothing on it; the unfilled segment, the arc track, an unstarted strip cell.

### Neutral
- **Deep Green-Grey Ground** (#141B17): the page.
- **Panel Green-Grey** (#19221D): header bar, echo bar, panels, menus, selected profile row.
- **Raised Moss** (#202B25): hover, current tab, pressed segment, command chip.
- **Log Well** (#0F1512): the only place darker than the ground: logs and configuration text, to mark them as pasted machine text.
- **Hairline** (#2A3730): row dividers, panel borders. **Control Edge** (#37473E): borders of buttons, steppers and segmented controls.
- **Pale Sage Ink** (#DDF0D8): primary text. **Quiet Ink** (#A9BEAC): secondary text and explanations. **Muted Ink** (#8A9F90): hints, ids, units, axis labels. **Log Dim** (#76897B): comment and dim lines inside a log well; it reads at about 4.9:1 on the well.

### Named Rules
**The One Voice Rule.** Pastel sage is the only accent. A second accent hue is never introduced; new meaning is expressed with a state colour, a shape or a mark.

**The Colour-On-Text Rule.** State colour lands on text, icons and thin marks (strips, bars, ring segments). Filled state backgrounds are limited to a 6 to 8 percent wash of the state colour with a 25 to 30 percent hairline, used to flag one row (a new serial-lane proposal in amber, the selected failing shard in coral). In the terminal, colour is on text only and a background is never painted.

**The Terminal Colour Rule.** Each state has a fixed terminal mapping, with a 16-colour fallback and a no-colour fallback in which the glyph carries the state. Passed is index 151 (green, `✓`); running and busy is 114 (bright green, `▶ ■`); waiting is 222 (yellow, `…`); preempted is 216 (magenta, `↺`); failed is 174 (red, `✗`); idle is 65 (bright black, `·`); memory cushion is 109 (cyan, `┃`); labels are 245 (bright black, plain). With NO_COLOR set, state must still be readable from glyphs alone. Glyphs are native to the terminal; the dashboard never uses them as icons.

**The Tonal Layer Rule.** Depth comes from ground, surface and raised, in that order, with a hairline between layers. A new surface picks one of these three rather than a new shade.

## Typography

**Display Font:** Inter (with system-ui, sans-serif)
**Body Font:** Inter
**Label/Mono Font:** JetBrains Mono (with ui-monospace, SFMono-Regular, monospace)

**Character:** Inter is a neutral interface sans drawn for small sizes on screens, close in feel to the system fonts people already read all day, so it lets the scope and the state colours lead; it carries the wordmark, headings and all prose. It was chosen as the embeddable match for the system font the first sketches fell back to. JetBrains Mono is kept for the things a person copies or greps. Both are self-hosted as Latin-subset woff2 files compiled into the daemon binary (Inter and JetBrains Mono, both under the SIL Open Font License 1.1; weights 300 to 700 and 400 to 600). There is no web font service, so the first paint never waits on a network and the page works over a tunnel. All numerals are tabular so changing figures do not jitter.

### Hierarchy
- **Display** (600, 30px, line-height 1, -0.02em): one figure only, the number at the centre of the scope ("1" free). Never used for page headings.
- **Headline** (600, 20px, -0.015em): the title of a detail screen (a gate's name).
- **Title** (600, 14px): section headings ("Running", "Waiting", "Serial lane") with a count in muted ink beside them; also the profile name. The wordmark is 16px, 600, -0.02em.
- **Lede** (600, 28px, line-height 1.1): the one figure that is the point of a screen ("212" gates this week), with its unit in 14px quiet ink, followed by comparison bars rather than a sentence.
- **Body** (400, 14px, line-height 1.45): row text and labels, in quiet ink; a lead figure is 500 in full ink or state colour.
- **Label** (500, 13px): buttons. Tabs are 13px regular.
- **Caption** (400, 12.5px, muted ink): hints under a dial, sub-lines, the echo bar, footers of a row.
- **Axis** (400, 11.5px, muted ink): chart axes and ticks; never below this size.
- **Mono** (400, 12 to 12.5px): ids, step names, paths, commands, logs and configuration text. Inline code in a row is 12px in muted ink.

### Named Rules
**The Mono Is For Copying Rule.** Monospace appears only on ids, step names, paths, commands, logs and configuration text. A label, a heading, a number in prose or a timeline row label is sans. Monospace text renders with ligatures off (`font-variant-ligatures: none` plus `"liga" 0, "calt" 0`), so a log line or command shows its literal characters: JetBrains Mono would otherwise draw `===` as one bar and `->` as an arrow. Declare it after any `font` shorthand, which resets both properties.

**The Sentence Case Rule.** All interface text is sentence case at its natural size. There are no uppercase tracked labels; hierarchy is made with weight, size and ink tone.

## Layout

A single column of hairline rows that becomes two columns when there is room. The shell is a size container, so every responsive change keys on the width of the shell, not the window; the same markup serves the full page and a 390 px phone frame.

- **Shell:** header bar (brand, section tabs, profile button, hold switch), body (18px top, 16px sides, 20px bottom), echo bar.
- **Now (700px and wider):** Running and Waiting fill the left column (1.75fr); the scope panel and serial lane sit right (minmax(250px, 1fr)), column gap 26px. Below 700px it is one column with a 22px gap.
- **Detail and profile screens (760px and wider):** gate detail is 1.4fr (log) to 1fr (explanation); profiles is a profile list (.85fr) beside the dials (1.5fr); settings and the two-up history blocks are two equal columns. Grid children carry `min-width: 0` so a no-wrap log can never widen its column.
- **Spacing rhythm:** 6px inside a row's step list, 10px between a row's elements, 16px panel and body padding, 22px between sections, 26px between major blocks. Row padding is 13px above and 14px below.
- **Rows:** an 18px icon column then content, divided by 1px hairlines; no row is a card.
- **At 560px and below:** the tabs wrap to their own full-width row and the hold switch shortens its label to "Hold". At 480px and below: the host name and run-row ids are hidden, a running row never shows its stepper and cancel, and the echo bar is hidden.
- **Echo bar:** hides its hint below 560px.

## Elevation & Depth

Flat by default. Depth is tonal (ground, then surface, then raised) with one-pixel hairlines; there are no shadows on rows, panels, buttons or the header. The only shadow in the system belongs to a floating menu (`box-shadow: 0 18px 36px -20px rgba(0,0,0,.75)`), a long soft drop that tells the eye the menu is above the page and nothing else. State emphasis uses an inset one-pixel ring or a 6 to 8 percent colour wash, never a drop shadow.

### Named Rules
**The Flat-Until-Floating Rule.** A surface casts a shadow only if it overlays other content and can be dismissed (the profile menu). Everything that lives in the page flow is flat.

**The Inset Mark Rule.** Selection and current state use inset marks: a 2px sage inset underline on the current tab, an inset hairline ring on a pressed segment. They never use an outer glow.

## Shapes

Soft but not pillowy. Radius grows with the size of the thing: 2 to 3px for bars and strip cells, 6px for chips of command text and segmented options, 8px for buttons and steppers, 10px for log wells and menu rows, 12px for panels and menus. Dots and thread-state markers are true circles. The scope is built from thirty-two annular segments (outer radius 92, inner radius 76 in a 200-unit box, a 2.2 degree gap, starting at twelve o'clock and running clockwise) with an inner memory arc (radius 62, 7 units thick). Icons are inline SVG, 16px, stroke 1.6, round caps and joins, drawn in `currentColor` so they take the ink or state colour of their row.

## Components

### Buttons
- **Shape:** gently rounded (8px); 13px, weight 500, 7px by 11px padding, 1px control-edge border, never wraps.
- **Default:** transparent with a control-edge border and full ink; hover raises to Raised Moss with a slightly lighter border (150 ms ease-out).
- **Primary:** Pastel Sage fill, Sage Ink text; hover lightens slightly. At most one per screen region; none of the built screens needs one, because each exists to be read.
- **Quiet:** no border, muted ink, 8px side padding; for Cancel and Dismiss. On hover a destructive quiet button turns coral with an 8 percent coral wash.
- **Disabled:** dimmed text and a hairline border, `not-allowed` cursor; the reason is written beside it ("Needs 7 days of records; 3 so far").
- **Focus:** a 2px Pastel Sage outline offset 2px, on every interactive element.

### Navigation
- **Header bar:** surface fill, hairline bottom border. Brand (the still 20px mark, the wordmark, then a hairline-separated host name), section tabs (Now, Gates, Profiles, History), then at the far end the profile button (a sage dot, the profile name, a chevron) and the hold switch.
- **Tabs:** 13px, quiet ink, 7px radius; current tab is raised with a 2px sage inset underline and full ink.
- **Profile menu:** a floating panel listing each profile with its one-line meaning and a "for" row (Until I switch back, 1 h, 2 h, Until...); its foot links "Edit profiles" and "Hold threads for a while...". It is the only place a profile is switched or threads are held.

### Rows (Running and Waiting)
- A row is an icon column (running, waiting, passed, failed icons in their state colour) plus a head line (project in 600, step in quiet ink, id in mono muted, then memory and elapsed time right-aligned as "1.4 GiB · 2m 31s"), then either a progress strip with a short count ("4 passed · 1 failed") or a wait sentence.
- **Row actions** (thread stepper, Cancel, Move to front, Prove) appear only on hover or keyboard focus; the focused row takes the surface fill. Each action's command shows in the echo bar.
- **Progress strip:** one 14 by 8px cell per unit, 3px gap; passed pale green, running a half-filled gradient cell, failed coral, queued an outlined empty cell.
- **Wait need:** the resource in mono ("threads", "mysql"), one 10px pip per unit (sage for free, amber outline for missing, running green for held by someone else), the holder's id when another gate holds it, and the estimate in amber ("~30 s"). The full sentence lives in the aria-label only. A row that is next in line says "next up" in sage.

### Controls for a number or a choice
- **Stepper:** minus, value, plus in one 8px-rounded bordered group; used for threads and memory margin. Focus rings the whole group.
- **Segmented control:** two or three text options in a bordered 8px group with 2px inner padding; the pressed option is raised with an inset hairline ring and full ink. Used for enumerations (New work: Starts, Hold heavy, Hold all) and for the profile menu's "for" row.
- **Dial row:** a label in 500, a hint line of a few words in muted caption beneath it, and the control on the right; rows are hairline-separated. The profile's config file sits collapsed beneath the dials, behind its path.

### Host scope (signature)
The focal object. Thirty-two segments: busy threads are Running Green at 85 percent; kept and held threads are outlined in sage, so what is kept is something you can count; free threads are Idle Track; the centre states the free count in display type with "free" beneath. A teal arc inside the ring is used memory in proportion to the whole, and a short amber tick marks the margin airspace never plans to use. A sage wedge with a fading trail and a thin radius line sweeps once every 8 seconds. Beneath it, a three-line legend keys every mark with a swatch of the same shape (filled square, outlined square, tick): busy and free; kept and held, with Release; memory used and the margin.

### Serial lane
A short list of paths under the scope, each with its repository and how long it has run alone; Prove appears on hover. A new proposal shows its actions (Add to lane, Dismiss) at rest. A new proposal gets the amber wash and says why in a sentence ("failed beside other shards, passed alone").

### Echo bar
A surface strip closing every screen: the focused control's command in a raised mono chip, and at the far end the key hint: a mono keycap "c" and the word "copy". It is the visible half of the one-control-path principle.

### Logs and configuration text
A Log Well with a hairline border, 10px radius, 12px mono at 1.6 line height, scrolling horizontally and never wrapping. Failing lines are coral, dim lines Log Dim. Configuration text uses ink for keys, pale green for quoted values and sage for table headers.

### Charts
Each chart is introduced by a short heading, never an explanatory sentence, and is coloured with the state colour of what it measures. The hourly chart plots 168 points over the 32-thread axis, in-use as a running-green area with a 1.3px line, held threads as a sage band hanging from the top edge, hairline gridlines at quarter steps, in-use clamped so the stack never exceeds 32. Its key gives each share as a percentage of the week. Per-day bars use Waiting Amber, the peak day at full strength and the rest at 55 percent, each labelled with its value. Axis labels are 11.5px and are never scaled down with the drawing.

### Timeline
One hairline-gridded track per shard, bars in passed, running or failed colour; an estimate is a dashed sage outline, queued work a dashed control-edge outline; a vertical sage "now" line; the selected row has the coral wash. Row labels are sans.

### States
Empty, lost contact, view only, a late change, a passing gate and the profile menu are each a short bold label plus at most one quiet fragment, with a 16px icon. Lost contact reads "Offline · 14 s" with the last reading time. View only shows the token field itself, with the command as its placeholder. A passing gate shows its time against the one-at-a-time time as two bars. Profiles in the list and the menu show a 32-step bar of the threads airspace may use, "30/32" and the margin, with a hold mark for held heavy starts.

## The home page

The website's home page follows everything above, with a display face, a drawing and fills of its own. The documentation pages and the dashboard do not use them.

**Display face.** B612 700, a face drawn for cockpit displays, for headings, the preset names, the agent names on the machine picture, the line above the simulation and the line over each strip (-0.035em on headings and preset names, -0.02em on the two kinds of line). B612 400 appears only on the "+" before "Name yours". Both cuts are served from the site under the SIL Open Font License 1.1. Body text stays Inter and commands stay JetBrains Mono.

**The machine picture.** An 8-core machine: one lane per core, one block per test file, filled in its agent's colour and marked with the file's language icon. A running block is at full strength and a finished one fades to about an eighth, so running work is always what stands out. A failed block is coral. The core kept for you is dimmer, carries keystroke marks and says so. The two strips under it draw one square per core and moment, filled in a run's colour or hollow when the core is idle. Both say that they are a drawing or a simulation, never a benchmark.

**Agent fills.** Five fills that tell agents apart, never a state: a0 to a4, with `on-a` for text on them.

| Token | Light | Dark |
| --- | --- | --- |
| a0 | `#7CBF77` | `#8FD08A` |
| a1 | `#6DB5AA` | `#86C3BA` |
| a2 | `#E0BE66` | `#E9CF8A` |
| a3 | `#E29F78` | `#E8B08C` |
| a4 | `#9DB49B` | `#DDF0D8` |
| on-a | `#10190F` | `#10190F` |

**Surfaces and scenery.** `band` is the one filled section (with `band-ink`, `band-2` and `band-line`), `sheet` the panel on it, `scope` the machine's ground. `cloud`, `tower-a`, `tower-b`, `glass`, `dusk`, `hill`, `land`, `tarmac`, `paint` and `jet` belong to the sky, the control tower and the airfield. All are in `site/static/css/tokens.css`.

**Both schemes.** The page follows the system, and its header switch can hold the other. `tokens.css` writes each colour once, as `light-dark(light, dark)`. The departures board stays dark in both, so `home.css` gives it the dark values.

## Do's and Don'ts

### Do:
- **Do** show every wait as its resource, pips, holder and estimate ("mysql ■■■■ g-7f3a ~2 min"), and keep the full sentence for the aria-label.
- **Do** pair every control with the `aspc` command it runs, shown in the echo bar at the foot of the screen; hide the bar only below 480px of shell width.
- **Do** treat a profile as a set of dials (CPUs kept free, a cap on airspace's threads, the memory margin, whether new work may start, per-repo priority), switched by hand, with an optional timer that returns to `desk`. Offer "Until I switch back" as well as timed options.
- **Do** require a token for every change, and say so plainly in the view-only state; viewing is open wherever the dashboard is served.
- **Do** use the sage focus outline (2px, offset 2px) on every interactive element.
- **Do** key every mark on the scope in a legend beside it, with a swatch of the same shape, so the drawing and the legend can never promise different things.
- **Do** keep live motion to the scope sweep (8 seconds, linear) and one ping (a pale-green ring that grows and fades over about 1.8 seconds) when a gate passes. Stop the sweep when contact with the daemon is lost, and both under reduced motion. The header mark is still.
- **Do** give each setting one home: switching profiles and holding threads in the header menu, a profile's dials on Profiles, machine-wide settings under the profile list, memory enforcement beside its evidence in History.
- **Do** show a row's actions only on hover or keyboard focus, and write state in short counts ("5/9") rather than sentences.
- **Do** keep text at or above 4.5:1 against its background (disabled controls are exempt, and say why they are disabled in words), and keep the smallest text at 11.5px.
- **Do** self-host fonts in the daemon binary and keep monospace for things a person copies.

### Don't:
- **Don't** build a grid of stat tiles with sparklines and chips; the host is drawn as the scope and numbers sit beside the mark they count.
- **Don't** add intro paragraphs, helper sentences under settings, or prose that explains what a mark already shows; a plan is a row of steps, a comparison is two bars, a reach setting is a set of chips.
- **Don't** nest a card inside a card. Rows are hairline-divided; a panel is the only container.
- **Don't** add a second accent colour, pure black, neon or glow. The darkest surface is Log Well (#0F1512), reserved for machine text.
- **Don't** fill a surface with a state colour; state is colour on text, icons and thin marks, with the single wash described above.
- **Don't** use monospace for headings, labels, prose numbers or timeline row labels.
- **Don't** use a drop shadow on anything that sits in the page flow.
- **Don't** let a control exist without a command. If `aspc` cannot do it, the dashboard does not offer it.
- **Don't** change profiles automatically; there is no game or idle detection, only a person's hand and an optional timer.
- **Don't** let a wait appear without a reason, or a status be a bare word.
- **Don't** load a font or any asset from the network.
