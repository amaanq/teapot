# teapot

A privacy-focused Twitter/X frontend written in Rust.

## Features

- **Privacy-focused**: No third-party JavaScript, tracking, ads, or remote fonts
- **RSS feeds**: Subscribe to any user's tweets
- **FxEmbed-style Discord embeds**:
  - Multiple images displayed in carousel on mobile
  - Videos play directly in the embed
  - Proper image dimensions for better layout
  - ActivityPub JSON endpoint for rich embeds

## Requirements

- Rust 1.96.1+
- Twitter/X session tokens for API access

## Building

```bash
# Goes without saying, but have rust installed
export TOPCOAT_COMMIT=$(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].dependencies.[] | select(.name == "topcoat").source' | sed 's/.*rev=//')
cargo install --git https://github.com/amaanq/topcoat --rev $TOPCOAT_COMMIT topcoat-cli
topcoat asset bundle --release
cargo build --release

# Or, if you use NixOS...
nix develop
cargo build --release
topcoat asset bundle --release
```

Or with Nix (pre-built binaries for `x86_64-linux`, `aarch64-linux`, and `aarch64-darwin` are cached on [ci.amaanq.com](https://ci.amaanq.com) and declared in `flake.nix` `nixConfig`):

```bash
nix build --accept-flake-config github:amaanq/teapot
```

To configure the binary cache permanently in `nix.conf` or NixOS `nix.settings`:

```ini
extra-substituters = https://ci.amaanq.com/nix-cache
extra-trusted-public-keys = ci.amaanq.com-1:nvZpUFAtJsa1V6q0l5SpCHzqDQSBan+ofJ5F6K+Zjv0=
```

## Configuration

1. Copy the example config:

```bash
cp config/teapot.example.toml config/teapot.toml
```

1. Edit `config/teapot.toml` with your settings.

2. Create a sessions file with your Twitter/X credentials:

```bash
cp sessions.example.jsonl sessions.jsonl
# Edit sessions.jsonl with your auth_token and ct0 from browser cookies
```

Cookie sessions use `auth_token` and `ct0`. OAuth sessions use
`oauth_token` and `oauth_secret`. See `sessions.example.jsonl` for the JSONL
shape. Never commit a real session or generated `teapot.toml`.

## Running

```bash
# Development
cargo run

# Production
./target/release/teapot
```

The server will start on `http://localhost:8080` by default.

## Getting Twitter Sessions

To use the Twitter API, you need session tokens from a logged-in Twitter account:

1. Log into Twitter/X in your browser
2. Open Developer Tools (F12) → Application → Cookies
3. Copy the values of `auth_token` and `ct0`
4. Add them to `sessions.jsonl`

## Project Structure

```
teapot/
├── src/
│   ├── main.rs          # Entry point
│   ├── config.rs        # Configuration
│   ├── error.rs         # Error types
│   ├── types/           # Data structures (User, Tweet, Timeline, etc.)
│   ├── api/             # Twitter API client, OAuth, parsing
│   ├── cache/           # In-process caching
│   ├── routes/          # HTTP route handlers
│   ├── views/           # Maud HTML templates
│   └── utils/           # Utilities (HMAC, formatters)
├── public/              # Static assets (CSS, JS, fonts)
├── config/              # Configuration files
└── Cargo.toml           # Dependencies
```

## Embed Improvements

This rewrite includes FxEmbed-style improvements for Discord embeds:

### Multiple Images

Discord can display all images from a tweet in a carousel. This works via an ActivityPub JSON endpoint at `/users/{username}/statuses/{id}` that returns media attachments.

### Video Playback

Videos can be played directly in Discord embeds using `twitter:player` meta tags:

- `twitter:player` - Embed URL
- `twitter:player:stream` - Direct MP4 URL
- `twitter:player:width/height` - Dimensions

### Image Dimensions

All images include `og:image:width` and `og:image:height` meta tags for proper layout.

## License

[GNU Affero General Public License v3.0](LICENSE)
