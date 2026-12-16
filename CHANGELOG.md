# Changes

## 1.0.0

The first version whose files will last: every later 1.x opens what this one writes.

- Programs for macOS, Linux and Windows to download.
- The whole database runs in the browser, on the new
  [website](https://zakiraliyev.github.io/gzSQL/).
- The file format is described in
  [docs/FORMAT.md](https://github.com/ZakirAliyev/gzSQL/blob/main/docs/FORMAT.md). Files of
  versions 0.2 to 0.13 open as they are. The first change brings them to the new format,
  and then older versions cannot open them any more.
- A file that needs a newer version of gzSQL is refused with a message that says so.
- `gzsql --version` and `gzsql --help`.

What came before is in the
[history of the code](https://github.com/ZakirAliyev/gzSQL/commits/main).
