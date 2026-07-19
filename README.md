# fff-zed

A terminal file picker that opens the selected file in Zed.

## Install

Prerequisites: Rust/Cargo, Git, [`bat`](https://github.com/sharkdp/bat), and the `zed` CLI. [`jj`](https://github.com/jj-vcs/jj) is optional and enables repository status colors.

```sh
git clone git@github.com:drew-harris/fff-zed.git
cd fff-zed
cargo install --path . --locked
```

Ensure `~/.cargo/bin` is in `PATH`, then run `fff` from the project directory you want to search.

To rebuild after pulling updates, rerun the `cargo install` command.
