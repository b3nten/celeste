---
name: bed-diagram
description: Read, write, edit, and validate `.diagram` files, the RON-based diagram format of bEd's `bedtime-diagram` crate (shapes, arrows, lines, text, groups). Use this whenever the user mentions bEd diagrams, `.diagram` files, the bedtime-diagram crate, or wants to create, modify, fix, generate, or review a diagram that lives in a `.diagram` file, even if they only say "draw/update the architecture diagram in the repo". Also use when changing the Rust code that reads or writes that format (`format.rs`, `model.rs`), since the format has invariants that are easy to break.
---

# bEd `.diagram` files

A `.diagram` file is [RON](https://github.com/ron-rs/ron) text, designed to be edited by people and language models as well as by the editor. Edit it directly as text. There is no binary layer.

Source of truth: `bedtime/crates/bedtime-diagram/src/format.rs` (the file codec) and `model.rs` (the types and defaults). If this skill and the source disagree, trust the source and tell the user.

## Shape of a file

```ron
(
    version: 1,
    elements: [
        (id: "api", shape: Rectangle(x: 0, y: 0, w: 160, h: 60), label: "API", rounded: true),
        (id: "backend", shape: Group, label: "Backend", padding: 24, children: [
            (id: "db", shape: Ellipse(x: 0, y: 120, w: 160, h: 60), label: "Postgres", fill: Blue),
        ]),
        (id: "calls", shape: Arrow(from: "api", to: "backend", via: [(200, 30)]), label: "SQL"),
        (shape: Text(at: (0, -40), text: "System overview", size: 28)),
    ],
)
```

- Root is a struct with `version` (required, currently `1`) and `elements` (optional, defaults to empty).
- A file with `version` greater than 1 is rejected. An empty or whitespace-only file is a valid empty diagram, so `touch new.diagram` works.
- Must be UTF-8. Maximum size is 64 MiB.
- RON options in effect: `Some(...)` is **never** written (`fill: Blue`, not `fill: Some(Blue)`), and a shape's box goes inside the shape's brackets (`Rectangle(x: 0, y: 0, w: 160, h: 60)`, not `Rectangle((x: 0, ...))`).

## Coordinates

The canvas is in abstract units: **X grows rightwards, Y grows downwards**. A box is its **top-left corner** `(x, y)` plus width `w` and height `h`. All coordinates are absolute, including those of a group's children. Write `w` and `h` as positive numbers.

## Elements

Each element is one RON struct. Only `shape` is required. Fields are written in this order, and omitted when they equal the default:

| Field | Meaning | Default |
|---|---|---|
| `id` | Name other elements refer to | none |
| `shape` | See below | required |
| `label` | Text carried by the element (see "Labels") | `""` |
| `stroke` | Color of outline, line or text | `Ink` |
| `fill` | Tint inside a closed shape | none |
| `width` | Stroke width | `2` |
| `dash` | Stroke style | `Solid` |
| `rounded` | Rounded corners (rectangles only) | `false` |
| `padding` | Group only: room between group frame and members | `16` |
| `children` | Group only: member elements | `[]` |

### Values

| Field | Allowed values |
|---|---|
| `stroke`, `fill` | `Ink` (theme text color, default), `Muted`, `Accent`, `Red`, `Green`, `Yellow`, `Blue`, `Magenta`, `Cyan` |
| `dash` | `Solid` (default), `Dashed`, `Dotted` |
| `start`, `end` (line heads) | `None` (default), `Arrow` |
| `from_side`, `to_side` | `Auto` (default), `Top`, `Right`, `Bottom`, `Left` |

Colors are names, not hex. They come from the active theme, so a diagram looks right in light and dark themes. Do not invent other values; the file will fail to parse.

### Shapes

- `Rectangle(x:, y:, w:, h:)`, `Ellipse(...)`, `Diamond(...)`: the same four numbers. A diamond is a rhombus touching the middle of each side of its box.
- `Arrow(from:, to:, via: [...], from_side:, to_side:, start:)`: a line with an arrowhead at its end. `via`, `from_side`, `to_side` and `start` are optional.
- `Line(from:, to:, via: [...], from_side:, to_side:, start:, end:)`: like `Arrow` with a head setting at each end.
- `Freehand(points: [(x, y), ...])`: a hand-drawn stroke.
- `Text(at: (x, y), text: "...", size: n)`: standalone text drawn from its top-left corner. `size` is optional (default `20`). `text` may contain newlines.
- `Group`: a container whose members are the element's `children`.

Writing convention: a line whose end head is `Arrow` is written as `Arrow`; otherwise as `Line`. For arrowheads at both ends use `Arrow(..., start: Arrow)`. For a plain line use `Line` with no heads. For an arrow at the start only, use `Line(..., start: Arrow)`.

### Line ends

`from` and `to` are either:
- a **string**: the `id` of an element the end is bound to (boxes and groups both work), or
- a **point** `(x, y)`: an end bound to nothing.

`via` lists only the **intermediate** bend points between the ends, as `(x, y)` tuples. Do not include the endpoints.

A bound end stays on the outline of its element wherever it moves. `from_side` / `to_side` choose where: `Auto` picks whichever side faces the way the line comes from and slides around the outline as things move; `Top`/`Right`/`Bottom`/`Left` pin it to the middle of that side. Sides are ignored (reset to `Auto`) for point ends.

### Labels

Only boxes (`Rectangle`, `Ellipse`, `Diamond`), lines/arrows and groups take a `label`. `Text` and `Freehand` do not; put text in `Text.text`.
- Box: label is centered inside, wrapped to the box width.
- Line/arrow: label sits halfway along it.
- Group: label is the frame's caption at its top-left. **A group with no label draws no frame at all**, so give it a label if it should be visible.

### Numbers and points

Write integers or decimals (`60` or `60.5`). The writer rounds to a hundredth and writes whole numbers without `.0`. Points are two-element tuples `(x, y)`, not structs.

## What is computed, not written

Never try to write these. They are derived on read and dropped on write:
- Where a bound line end meets the outline of its element.
- A group's box: its members' bounds grown by `padding` on every side, plus 28 units of extra room above for the label if it has one.
- Internal numeric element handles.

## Rules the reader enforces

Violations make the whole file fail to open, with an error message:

1. **`id`s are globally unique**, across groups and nesting levels ("Two elements have the id ...").
2. **`id` must not be an empty string.** Omit the field instead.
3. **No group inside a group.** Nesting is one level deep.
4. **`children` only on a `Group`**, and **`padding` only on a `Group`**.
5. **Line ends that name an element must name one that exists**, and a line must not be bound to itself.
6. **`version` must be present and at most 1.**
7. The model adds no further checks: its constructor only re-checks duplicate names and handles, which rule 1 already covers.

Lines, text and freehand may be children of a group.

## Ids and automatic names

An `id` is only needed when something refers to the element. Omit it on decorative elements.

When the editor loads a file it gives every unnamed element a name of the form `kind-N`, with kinds `rect`, `ellipse`, `diamond`, `arrow` (a line with any arrowhead), `line`, `freehand`, `text`, `group`, and N one above the highest existing number of that kind. **After a load and save these names are written back as `id`s.** The editor makes names the same way, so if you hand-write ids, avoid choosing `kind-N` names that you don't intend as such, or you may confuse readers about which elements the editor created. Meaningful ids (`"api"`, `"db"`) are better.

## Ordering

Array order is back to front: later elements draw on top. A group comes first, and its members follow, in front of it. List shapes before the lines that connect them so lines draw on top.

## Layout guidance

- Example sizes: 160x60 boxes with 60 to 120 units between neighbors leave room for readable arrows. These are conventions, not rules.
- Group frames extend outward from members: leave at least `padding` (default 16) on every side, and 28 more above if the group has a label, between a group's members and anything neighboring.
- For text placement, the editor estimates a text block as roughly `longest_line_chars * size * 0.6` wide and `line_count * size * 1.3` high.
- For routed arrows around obstacles, add `via` points. Keep them away from box interiors.

## Workflow

### Reading
1. Read the file as text and check `version` first.
2. Build a map of `id` to shape and label. Resolve each `from`/`to` string against it.
3. Remember coordinates are absolute and Y increases downwards.

### Writing or editing
1. For an existing file, **change as little as possible**. The format puts one element per line precisely so diffs stay small. Match the existing style and order.
2. Keep each element on one line. A group is written as its opening fields, then `children: [`, one child per line indented 4 more spaces, then `]),`.
3. Omit fields that equal their defaults (`label: ""`, `rounded: false`, `stroke: Ink`, `dash: Solid`, `children: []`, and so on).
4. When adding a connector, give both target shapes an `id` first, then reference them by name.
5. When deleting a shape, also delete or re-target every line whose `from`/`to` names it, or the file will not open. Deleting a group means deleting or moving its children out.
6. When renaming an `id`, update every `from`/`to` that mentions it.
7. A new file starts as `(version: 1, elements: [])`.

### Round-trip behavior (tell the user when relevant)
When the editor saves a file it re-serializes it canonically: it normalizes number formatting, drops default-valued fields, reflows whitespace, and adds `kind-N` ids to unnamed elements. **RON comments in a hand-written file are lost on save**, so do not rely on them for lasting documentation.
