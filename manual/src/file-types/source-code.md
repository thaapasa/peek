# Source code

peek shows source files as syntax-highlighted text. It uses
[syntect](https://github.com/trishume/syntect) with the extended grammars from
[two-face](https://github.com/Enselic/two-face), the same set that bat uses. These cover more than
100 languages, including Rust, Python, JavaScript, TypeScript, C, C++, Java, Go, Ruby, Shell, TOML,
and Dockerfile.

![Rust source rendered with syntax highlighting](../img/source-highlight.svg)

_When you open a recognized source file, peek highlights it automatically. The highlight colors
follow the active [color theme](../viewer/themes.md)._

If peek doesn't detect the language, set it with `-L`:

```sh
cat script | peek -L bash
peek -L rust unknown_file
```

## Config files

peek highlights config files the same way. These include `.ini`, `.cfg`, `.conf`, `.properties`,
`.env`, `.hcl`, and `.tf` files. peek also matches files by name, such as `Makefile`, `Dockerfile`,
`.gitignore`, and `.editorconfig`.

Some file names have a misleading extension or none at all. peek handles a few of these as special
cases:

- `.env.local`, `.env.production`, and `.envrc` highlight as `.env`.
- `justfile` uses the Makefile grammar.
- `.dockerignore` uses the gitignore grammar.

Formats without a grammar, such as `.dhall` and `.cue`, show as plain text.

## Line numbers

Line numbers are off by default. To turn them on at startup, use `-n` or `--line-numbers`. To toggle
them in the viewer, press `l`.

## Soft wrap

Soft wrap is on by default. To toggle it, press `w`. When wrap is off, `Left` and `Right` pan the
viewport horizontally, like `less -S`.

## SQL

peek shows `.sql`, `.ddl`, `.dml`, `.psql`, and `.pgsql` files as highlighted source. The Info view
adds an SQL section with these details:

- The dialect that peek guesses. It can be PostgreSQL, MySQL, SQLite, T-SQL, or generic.
- The number of statements in each category. The categories are DDL, DML, DQL, TCL, and Other.
- Lists of the objects that the file creates: tables, views, indexes, functions, and triggers.
- The number of comment lines.
- A flag that shows whether the file has an inline `$$ … $$` PL/pgSQL block.

## CSS

peek shows `.css` files as highlighted source. The Info view adds a CSS section with these details:

- The number of style rules, including nested rules.
- The number of selectors, with a histogram by kind: class, ID, element, pseudo, attribute, and
  universal.
- The number of custom properties.
- The number of `@media` and `@keyframes` rules.
- A list of `@import` rules, with external URLs flagged.

A Colors section shows the colors of the stylesheet as block swatches, with the most frequent color
first. peek doesn't count color words inside selectors, strings, or comments as colors.

## Styled terminal text

Use `--sgr` to view text whose colors and styles are encoded as **ANSI escape codes**. More
precisely, peek interprets their text-styling function, **Select Graphic Rendition (SGR)**, defined
by ECMA-48. For example, `ESC[1m` selects bold text and `ESC[31m` selects red text. SGR is the
styling part of the broader family commonly called ANSI escape codes.

This input mode works with files and stdin. It displays the supplied text instead of applying syntax
highlighting or rendering Markdown, HTML, or structured data.

You can use peek as your man-page pager:

```sh
MANPAGER='peek --sgr' man man
```

To keep that setting, add `export MANPAGER='peek --sgr'` to your shell configuration. The system's
`man` formatter interprets the roff macros. Peek displays its formatted output. Peek preserves the
existing line breaks. It doesn't reformat the manual when you resize the terminal. Press `w` to turn
soft wrap off and use `Left` and `Right` to pan wide lines.

You can also view colored diffs, directory listings, search results, and saved command output:

```sh
git -c color.ui=always diff | peek --sgr
ls --color=always | peek --sgr
rg --color=always 'pattern' src/ | peek --sgr
peek --sgr saved-output.log
```

Commands often turn off styling when their output is piped. The explicit color options keep that
styling enabled. The `ls --color=always` example uses GNU `ls` syntax.

Peek supports bold, faint, italic, underline, reverse video, conceal, strikeout, standard colors,
bright colors, 256-color palettes, RGB colors, and style resets. It also interprets legacy backspace
overstrikes used for bold and underlined text. Tabs expand at eight-column stops. Searching and
wrapping use visible text, so formatting codes don't count toward line length or appear as search
results.

`--sgr` isn't a terminal emulator. It filters cursor movement, screen-clearing commands, hyperlinks,
and other unsupported escape sequences. It doesn't reconstruct output from applications that redraw
the screen or overwrite progress lines.

The output follows `--color`. When stdout is a pipe, automatic color selection removes styling. Use
`--color truecolor` to retain styling in a downstream pipe, or `--plain` to normalize the text
without styles. `--sgr` can't be combined with `--raw`, `--language`, `--manual`, `--list`, or
`--extract`.
