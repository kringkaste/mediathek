# mediathek

TUI (Rust + ratatui) and services for batch-downloading videos from German-language media libraries (ARD, ZDF, arte,
ORF, SRF, 3sat, KiKA …). The search uses the public index of [MediathekViewWeb](https://mediathekviewweb.de).

- Search, collect videos into a job **in the order you want**, name them with templates and a live preview
- **Subscriptions**: saved searches that report every new video once, into an inbox or straight into the queue
- **Standalone** (the TUI downloads by itself) or with **two services** (search timer and download worker)
- MP4 and HLS → **MKV without re-encoding**, subtitles are converted and embedded as an SRT track
- **Bandwidth limit** in Mbit/s for all downloads together, adjustable while they are running
- Incomplete downloads are detected and retried; the queue survives restarts
- User interface in English and German

## Quick start

```sh
nix-build && ./result/bin/mediathek
```

No setup needed: in the default standalone mode the TUI works through the queue itself. Quitting stops running
downloads; the next start offers to resume them (they start over).

## Search syntax

| Term | Matches |
|---|---|
| `word` | topic or title |
| `#topic` `+title` `!channel` `*description` | only this field; the same field twice means "or" |
| `>60` `<120` | duration in minutes |
| `-word` | excludes topics and titles containing it |
| `-!channel` `-#topic` `-+title` | excludes by this field only; `-!ARTE` covers all ARTE channels |
| `#"Der Alte"` or `#Der,Alte` | phrases with spaces |

A duration is enough for a search, e.g. `>80 -sport`; exclusions alone are not. `-sport` also hides "Transport".

Audio description, sign language, original versions and trailers are hidden; `v` shows them.

**Default filter:** applies to every search and subscription, also in the search service.

```toml
[search]
filter = "-!ORF -!ARTE.FR -Wetter >5"
```

It may contain exclusions, durations and channels. What a search names explicitly wins: `!ORF tatort` finds ORF, and
any duration replaces the one from the filter. `f` turns the filter off for searches in the TUI. If you relax the filter
later, subscriptions report the videos it has hidden so far as new.

## Keys

| Screen | Keys |
|---|---|
| everywhere | `F1`–`F4` (or `1`–`4` outside of text fields) screens, `q` / `Ctrl+C` quit |
| **1 Search** | `Enter` search, `Tab` results / job / search field, `Space` add or remove, `a` add all (oldest first), `m` more results, `v` variants, `f` default filter on/off, `s` season break, `S` subscribe to this search · job list: `K/J` or `Shift+↑/↓` move, `d` remove, `D` clear · `n` next |
| **Target** | `↑/↓/Tab` field, `Enter` on the target directory opens the picker, `F5` or `Ctrl+F` numbered / dated / movie names, `F6` or `Ctrl+O` quality · `F10` or `Ctrl+G` start |
| **2 Subscriptions** | `n` new, `Enter` edit, `Space` on/off, `r` search now, `R` search all, `d` delete · form: `F10` or `Ctrl+S` save |
| **3 Inbox** | `Space` mark, `a` all, `Enter` download, `x` dismiss |
| **4 Queue** | `K/J` move, `d` cancel or remove, `r` retry, `p` pause (running downloads finish), `b` bandwidth, `c` clear finished |

## Naming

Placeholders: `{topic}`, `{title}`, `{channel}`, `{date}`, `{season}`, `{episode}`. Pad numbers with `:02`. A `/`
creates subdirectories, `.mkv` is appended.

- **Numbered:** `{topic}/Season {season:02}/{topic} - S{season:02}E{episode:02}`. Season and episode come from the title
  (`(S03/E07)`). Videos without them are counted by their position; a season break (`s`) starts the next season at
  episode 1.
- **Dated:** `{topic}/{topic} - {date} - {title}`. Titles can be changed one by one.
- **Movies** (`F5`): `{title}/{title}`, every video has its own title. Select it in the list, press `Enter` and type the
  title (empty = back to the suggestion). `Looper - Spielfilm, USA 2012` is suggested as `Looper (2012)`. The mode stays
  until the job starts. Template: `movie_template` under `[naming]`.

Subscriptions have no order to count, so they use the number from the title and otherwise the dated template.

## Subscriptions

When saving, the TUI shows the current hits and asks whether to take them or to report future ones only. After that,
every video is reported once, even if the index gives it a new ID.

With more than 2000 hits on the server, saving looks at the newest 2000 and every later run at the newest 1000. That is
plenty for `>80` (about two weeks), but a very broad search may miss videos if it does not run for a while.

Standalone, subscriptions run when the TUI starts (at most once per hour) and with `r`/`R`. With the services, the timer
runs them.

## Services on NixOS

```nix
{
  imports = [ /path/to/mediathek/module.nix ];

  services.mediathek = {
    enable = true;
    users = [ "alice" ];               # may use the TUI
    downloadDirs = [ "/srv/videos" ];  # the first one is the default target
    settings = {
      download.parallel = 2;
      network.limit_mbit = 50;
    };
  };

  # must exist and be writable for the group
  systemd.tmpfiles.rules = [ "d /srv/videos 2775 root mediathek -" ];
}
```

This sets up `mediathek-download.service`, the hourly `mediathek-search.timer` and a `mediathek` command that uses the
same database. Log in again after the first activation, so that the group membership applies.

`mode = "user"` gives every user in `users` their own queue and services instead. They run while the user is logged in,
or always with `users.users.alice.linger = true`.

Without the module: set `mode = "service"` under `[download]`, run `mediathek download` permanently and
`mediathek search` regularly.

## Static binary (for machines without Nix)

```sh
nix-shell --run ./scripts/build-static.sh   # → dist/mediathek (static-pie, glibc crt-static)
```

Runs on any x86_64 Linux. SQLite and the CA certificates are included; `ffmpeg` and `ffprobe` must be in the `PATH` or be
configured under `[tools]`.

## Network

- **User agent:** `mediathek/<version>` for the search, subtitles and downloads; change it with `user_agent` under
  `[network]`. ORF rejects the default of ffmpeg.
- **Bandwidth:** `limit_mbit` under `[network]`, or `b` in the queue. The value from the queue wins until it is cleared.
  ffmpeg cannot limit by Mbit/s, so its traffic passes through a small proxy inside the program (`127.0.0.1`, random
  port and password). HTTPS stays encrypted. The search and subtitles are not limited.
- Some videos are only available in their own country; the queue says so if the broadcaster reports it.

## Notifications

`[notify]` in the config takes a shell command. The data is passed as `MEDIATHEK_*` environment variables (listed in
`config.example.toml`). Check the setup with `mediathek --test-notify`.

| Event | When | Switch |
|---|---|---|
| `finished` | the queue is done | |
| `item_failed` | a download failed | `on_failure` |
| `new_hits` | `mediathek search` found new videos for the inbox | `on_new_hits` |
| `search_failed` | subscriptions had no successful search for 24 hours; reported once until they work again | `on_search_failure` |

The last two only come from `mediathek search` (the timer), not from searches in the TUI.

## Files

| Path | Content |
|---|---|
| `~/.config/mediathek/config.toml` | configuration (see `config.example.toml`); override with `--config` or `$MEDIATHEK_CONFIG` |
| `~/.local/state/mediathek/mediathek.db` | subscriptions, inbox and queue |
| `~/.local/state/mediathek/logs/` | ffmpeg output per download; logs without a queue entry are removed when the worker starts |

The system service keeps the state in `/var/lib/mediathek`; change the directory with `state` under `[paths]`.

The language follows the system locale (`LC_ALL`, `LC_MESSAGES`, `LANG`) unless `language` is set. The texts live in
`locales/*.toml`.

## Development

```sh
nix-shell
cargo test             # includes downloads from a local web server
cargo run
nix-build test.nix     # VM test of the NixOS module in both modes
```

## License

[MIT](LICENSE)
