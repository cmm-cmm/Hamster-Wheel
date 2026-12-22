title: Static files
nav: Static files
description: Serve a website or a built front end, with compression and caching.
---
## A basic site {#basic}

```toml
[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
```

A folder is answered with its `index.html`. There are no folder listings. Browser caching (`ETag`, `304`) and partial downloads work without any setting.

## How a URL becomes a file {#mapping}

The **whole** URL path is added to `root`, including the location's own `path`:

| `path` | `root` | Request | File |
| --- | --- | --- | --- |
| `/` | `/srv/www/public` | `/img/a.png` | `/srv/www/public/img/a.png` |
| `/build` | `/srv/app/public` | `/build/app.js` | `/srv/app/public/build/app.js` |
| `/favicon.ico` | `/srv/app/public` | `/favicon.ico` | `/srv/app/public/favicon.ico` |

> **Common mistake:** `path = "/build"` with `root = "/srv/app/public/build"` looks for `public/build/build/app.js` and answers `404`. Leave the last part out of `root`.

`root` must be a folder. A link inside it that leads outside is refused, so nobody can reach other files through it.

## Compression {#compression}

```toml
[[hosts.locations]]
path = "/"
handler = "static"
root = "/srv/www/public"
precompressed = ["br", "zstd", "gzip"]
compress = ["zstd", "br", "gzip"]
```

- `compress` compresses text such as HTML, CSS, JavaScript, JSON and SVG while sending it. It also works for PHP and proxy locations.
- `precompressed` uses files you compressed beforehand: `app.js.br`, `app.js.zst` or `app.js.gz` next to `app.js`. This costs no processor time per request.

The browser says which formats it accepts, and the first match in your list is used. Images, video and archives are already compressed and are left alone.

## Caching in the browser {#caching}

Build tools such as Vite put a fingerprint in file names, so those files can be cached for a year. Give them their own location:

```toml
[[hosts.locations]]
path = "/assets"
handler = "static"
root = "/srv/www/public"

[hosts.locations.headers]
Cache-Control = "public, max-age=31536000, immutable"
```

Do not do this for `index.html`: visitors would keep the old page after an update.

## Single-page applications {#spa}

React, Vue and similar applications often handle addresses such as `/profile/42` in the browser. Hamster Wheel has no setting that answers unknown paths with `index.html`: opening such an address directly gives `404`. You can:

- use hash routing, with addresses such as `/#/profile/42`;
- generate a page for each address, as static site generators do;
- serve the front end from your application, for example a Laravel route that returns the page.
