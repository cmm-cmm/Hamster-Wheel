#!/usr/bin/env python3
"""Builds the website: website/ (sources) -> site/ (what Cloudflare serves).

    python website/build.py            write the pages
    python website/build.py --check    fail when site/ is not what the sources give

Python's standard library only. The output is committed, so a deploy needs no
build step. After a release, change RELEASE below, then run this script.

Sources:
  website/home.<lang>.html     body of the home page
  website/docs/<lang>/*.md     documentation; every page exists in both languages
  website/llms.txt             summary for AI assistants

Markdown here is a small subset: headings with an explicit {#id}, paragraphs,
lists, tables, fenced code, quotes (a quote is a note box), `code`, **bold**
and links. Link targets `docs:page#id` and `gh:path/in/repository` are checked.
In website/docs/vi, a line `@@code` stands for the English page's next code
block, so the code cannot differ. Lines `@@ English => Vietnamese` right after
it translate comments in that block.
"""

import html
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "website"
OUT = ROOT / "site"
ORIGIN = "https://hamsterwheel.konexforge.com"
REPO = "https://github.com/cmm-cmm/Hamster-Wheel"

# Sizes are the GitHub release assets', in decimal megabytes.
RELEASE = {
    "VERSION": "1.1.1",
    "RELEASE_DATE": "2026-12-23",
    "ZIP_SIZE": "5.0 MB",
    "DEB_SIZE": "3.7 MB",
    "TGZ_SIZE": "5.1 MB",
}
_year, _month, _day = (int(part) for part in RELEASE["RELEASE_DATE"].split("-"))
_months = "January February March April May June July August September October November December".split()
RELEASE["RELEASE_DATE_EN"] = f"{_months[_month - 1]} {_day}, {_year}"
RELEASE["RELEASE_DATE_VI"] = f"{_day}/{_month}/{_year}"
UPDATED = "2026-12-23"  # last content change; dateModified and the sitemap
ASSETS = "5"  # ?v= of site.css and site.js, which are cached for a day

LANGS = ("en", "vi")
GROUPS = [
    ({"en": "Start here", "vi": "Bắt đầu"}, ["index", "quick-start"]),
    ({"en": "Install", "vi": "Cài đặt"}, ["windows", "linux", "docker"]),
    (
        {"en": "Set up your site", "vi": "Thiết lập website"},
        ["configuration", "static-files", "https", "laravel-symfony", "php-workers", "php-fpm", "reverse-proxy"],
    ),
    ({"en": "Run it", "vi": "Vận hành"}, ["operations", "troubleshooting"]),
]
PAGES = [page for _, pages in GROUPS for page in pages]

TEXT = {
    "en": {
        "skip": "Skip to content", "home": "Hamster Wheel home", "nav": "Main navigation",
        "docs": "Docs", "features": "Features", "bench": "Benchmarks", "download": "Download",
        "faq": "FAQ", "lang": "Language", "theme": "Switch between light and dark",
        "docnav": "Documentation", "toc": "On this page", "prev": "Previous", "next": "Next",
        "edit": "Suggest a change to this page", "for": "For Hamster Wheel",
        "tag": "A web and PHP application server in one program. Free and open source, by KonexForge.",
        "releases": "Releases", "notes": "Release notes", "changelog": "Changelog",
        "community": "Community", "source": "Source code", "issue": "Report a problem",
        "security": "Report a vulnerability", "contributing": "Contributing", "also": "Also by KonexForge",
        "license": "MIT License", "note": "Note",
    },
    "vi": {
        "skip": "Chuyển tới nội dung", "home": "Trang chủ Hamster Wheel", "nav": "Điều hướng chính",
        "docs": "Tài liệu", "features": "Tính năng", "bench": "Hiệu năng", "download": "Tải về",
        "faq": "Hỏi đáp", "lang": "Ngôn ngữ", "theme": "Đổi giao diện sáng hoặc tối",
        "docnav": "Tài liệu", "toc": "Trong trang này", "prev": "Trang trước", "next": "Trang sau",
        "edit": "Góp ý sửa trang này", "for": "Dành cho Hamster Wheel",
        "tag": "Máy chủ web và ứng dụng PHP trong một chương trình. Miễn phí, mã nguồn mở, do KonexForge phát triển.",
        "releases": "Phát hành", "notes": "Ghi chú phát hành", "changelog": "Lịch sử thay đổi",
        "community": "Cộng đồng", "source": "Mã nguồn", "issue": "Báo lỗi",
        "security": "Báo lỗ hổng bảo mật", "contributing": "Đóng góp", "also": "Sản phẩm khác của KonexForge",
        "license": "Giấy phép MIT", "note": "Lưu ý",
    },
}


class BuildError(Exception):
    pass


def base(lang):
    return "/" if lang == "en" else "/vi/"


def doc_url(lang, page):
    return base(lang) + "docs/" + ("" if page == "index" else page + "/")


def release_text(text):
    for key, value in RELEASE.items():
        text = text.replace("{{" + key + "}}", value)
    left = re.search(r"\{\{[A-Z_]+\}\}", text)
    if left:
        raise BuildError(f"unknown placeholder {left.group()}")
    return text


# ---------- Code ----------

def span(kind, text):
    return f'<span class="{kind}">{html.escape(text, quote=False)}</span>'


TOML_VALUE = re.compile(r'(?P<v>"[^"]*")|(?P<c>#.*)|(?P<n>\b(?:true|false|\d+)\b)')


def toml_value(text):
    out, at = [], 0
    for match in TOML_VALUE.finditer(text):
        out.append(html.escape(text[at:match.start()], quote=False))
        out.append(span(match.lastgroup, match.group()))
        at = match.end()
    out.append(html.escape(text[at:], quote=False))
    return "".join(out)


def highlight(line, lang):
    stripped = line.strip()
    if lang == "toml":
        if stripped.startswith("["):
            head, _, tail = line.partition("#")
            return span("s", head) + (span("c", "#" + tail) if tail else "")
        key = re.match(r"([\w.-]+)(\s*=\s*)(.*)$", line)
        if key:
            return span("k", key[1]) + html.escape(key[2]) + toml_value(key[3])
        return toml_value(line)
    if lang in ("sh", "powershell", "yaml", "ini", "dockerfile") and stripped.startswith(("#", ";")):
        return span("c", line)
    return html.escape(line, quote=False)


def code_block(lines, info):
    lang, _, title = info.partition(" ")
    body = "\n".join(highlight(line, lang) for line in lines)
    head = f'<div class="cmd-head">{html.escape(title)}</div>' if title else ""
    kind = " cmd-out" if lang == "text" else ""
    return f'<div class="cmd{kind}">{head}<pre tabindex="0">{body}</pre></div>'


# ---------- Markdown ----------

class Page:
    """One Markdown page: its front matter, HTML, headings and links."""

    def __init__(self, lang, name):
        self.lang, self.name = lang, name
        self.path = SRC / "docs" / lang / f"{name}.md"
        text = release_text(self.path.read_text(encoding="utf-8")).replace("\r\n", "\n")
        front, _, self.markdown = text.partition("\n---\n")
        self.meta = dict(line.split(": ", 1) for line in front.splitlines())
        for key in ("title", "nav", "description"):
            if key not in self.meta:
                raise BuildError(f"{self.path}: no {key}")
        if lang != "en":
            self.markdown = self.with_english_code(self.markdown)
        self.headings, self.links, self.codes = [], [], []
        self.html = self.blocks(self.markdown.strip("\n").split("\n"))

    def with_english_code(self, markdown):
        english = release_text((SRC / "docs" / "en" / f"{self.name}.md").read_text(encoding="utf-8"))
        blocks = re.findall(r"^```.*?^```$", english.replace("\r\n", "\n"), flags=re.S | re.M)
        used = 0

        def insert(match):
            nonlocal used
            if used == len(blocks):
                raise BuildError(f"{self.path}: more @@code lines than English code blocks")
            block = blocks[used]
            used += 1
            for line in match[1].splitlines():
                old, _, new = line[3:].partition(" => ")
                if old not in block or not new:
                    raise BuildError(f"{self.path}: not in the English code: {old}")
                block = block.replace(old, new)
            return block + "\n"

        markdown = re.sub(r"^@@code\n((?:@@ .*\n)*)", insert, markdown + "\n", flags=re.M)
        if used != len(blocks):
            raise BuildError(f"{self.path}: uses {used} of {len(blocks)} English code blocks")
        return markdown

    def link(self, match):
        label, target = match[1], match[2]
        if target.startswith("docs:"):
            name, _, anchor = target[5:].partition("#")
            self.links.append((name, anchor))
            href, rest = doc_url(self.lang, name) + ("#" + anchor if anchor else ""), ""
        elif target.startswith("gh:"):
            path = target[3:]
            if not (ROOT / path).exists():
                raise BuildError(f"{self.path}: {path} is not in the repository")
            href, rest = f"{REPO}/blob/main/{path}", ' target="_blank" rel="noopener"'
        elif target.startswith("#"):
            self.links.append((self.name, target[1:]))
            href, rest = target, ""
        elif target.startswith("/"):
            href, rest = target, ""
        else:
            href, rest = target, ' target="_blank" rel="noopener"'
        return f'<a href="{html.escape(href)}"{rest}>{label}</a>'

    def inline(self, text):
        parts = re.split(r"(`[^`]+`)", text)
        for index, part in enumerate(parts):
            if index % 2:
                parts[index] = f"\0{index}\0"
        joined = html.escape("".join(parts), quote=False)
        joined = re.sub(r"\*\*(.+?)\*\*", r"<strong>\1</strong>", joined)
        joined = re.sub(r"\[([^\]]+)\]\(([^)\s]+)\)", self.link, joined)
        original = re.split(r"(`[^`]+`)", text)
        return re.sub(
            "\0(\\d+)\0",
            lambda m: "<code>" + html.escape(original[int(m[1])][1:-1], quote=False) + "</code>",
            joined,
        )

    def blocks(self, lines):
        out, i = [], 0
        while i < len(lines):
            line = lines[i]
            if not line.strip():
                i += 1
            elif line.startswith("```"):
                end = i + 1
                while end < len(lines) and lines[end] != "```":
                    end += 1
                if end == len(lines):
                    raise BuildError(f"{self.path}: unclosed code block: {line}")
                info, code = line[3:], lines[i + 1:end]
                self.codes.append((info.split(" ")[0], "\n".join(code)))
                out.append(code_block(code, info))
                i = end + 1
            elif line.startswith("#"):
                match = re.match(r"(#{2,3}) (.+?) \{#([a-z0-9-]+)\}$", line)
                if not match:
                    raise BuildError(f"{self.path}: heading without {{#id}}: {line}")
                level, title, anchor = len(match[1]), self.inline(match[2]), match[3]
                self.headings.append((level, anchor, title))
                out.append(
                    f'<h{level} id="{anchor}">{title}'
                    f'<a class="anchor" href="#{anchor}" aria-hidden="true" tabindex="-1">#</a></h{level}>'
                )
                i += 1
            elif line.startswith("|"):
                rows = []
                while i < len(lines) and lines[i].startswith("|"):
                    # `\|` is a bar inside a cell.
                    cells = re.split(r"(?<!\\)\|", lines[i].strip()[1:-1])
                    rows.append([self.inline(cell.strip().replace("\\|", "|")) for cell in cells])
                    i += 1
                if len({len(row) for row in rows}) != 1:
                    raise BuildError(f"{self.path}: uneven table: {rows[0]}")
                head = "".join(f"<th scope=\"col\">{cell}</th>" for cell in rows[0])
                body = "".join(
                    "<tr>" + "".join(f"<td>{cell}</td>" for cell in row) + "</tr>" for row in rows[2:]
                )
                out.append(
                    f'<div class="table" tabindex="0"><table><thead><tr>{head}</tr></thead>'
                    f"<tbody>{body}</tbody></table></div>"
                )
            elif line.startswith(">"):
                quote = []
                while i < len(lines) and lines[i].startswith(">"):
                    quote.append(lines[i][1:].removeprefix(" "))
                    i += 1
                out.append(f'<div class="note">{self.blocks(quote)}</div>')
            elif re.match(r"(- |\d+\. )", line):
                tag = "ul" if line.startswith("- ") else "ol"
                marker = re.compile(r"- " if tag == "ul" else r"\d+\. ")
                items = []
                while i < len(lines):
                    match = marker.match(lines[i])
                    if match:
                        items.append([lines[i][match.end():]])
                    elif lines[i].startswith("  ") or (
                        not lines[i].strip() and i + 1 < len(lines)
                        and (lines[i + 1].startswith("  ") or marker.match(lines[i + 1]))
                    ):
                        items[-1].append(re.sub(r"^ {2,3}", "", lines[i]))
                    else:
                        break
                    i += 1
                rendered = []
                for item in items:
                    inner = self.blocks(item)
                    if inner.count("<p>") == 1 and inner.startswith("<p>"):
                        inner = inner.replace("<p>", "", 1).replace("</p>", "", 1)
                    rendered.append(f"<li>{inner}</li>")
                out.append(f"<{tag}>{''.join(rendered)}</{tag}>")
            else:
                text = []
                while i < len(lines) and lines[i].strip() and not re.match(r"(```|#|\||>|- |\d+\. )", lines[i]):
                    text.append(lines[i].strip())
                    i += 1
                out.append(f"<p>{self.inline(' '.join(text))}</p>")
        return "\n".join(out)


# ---------- Page shell ----------

def head(lang, title, description, urls, image_alt, kind, ld):
    other = "vi" if lang == "en" else "en"
    image = f"{ORIGIN}/assets/og-image{'-vi' if lang == 'vi' else ''}.png?v={ASSETS}"
    esc = html.escape
    data = json.dumps(ld, ensure_ascii=False, indent=1).replace("</", "<\\/")
    return f"""<!doctype html>
<html lang="{lang}" class="no-js">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{esc(title)}</title>
<meta name="description" content="{esc(description)}">
<link rel="canonical" href="{ORIGIN}{urls[lang]}">
<link rel="alternate" hreflang="en" href="{ORIGIN}{urls['en']}">
<link rel="alternate" hreflang="vi" href="{ORIGIN}{urls['vi']}">
<link rel="alternate" hreflang="x-default" href="{ORIGIN}{urls['en']}">
<meta name="robots" content="index, follow, max-image-preview:large, max-snippet:-1">
<meta name="author" content="KonexForge">
<meta name="theme-color" content="#0a0d12" media="(prefers-color-scheme: dark)">
<meta name="theme-color" content="#faf9f6" media="(prefers-color-scheme: light)">
<meta property="og:type" content="{kind}">
<meta property="og:site_name" content="Hamster Wheel">
<meta property="og:title" content="{esc(title)}">
<meta property="og:description" content="{esc(description)}">
<meta property="og:url" content="{ORIGIN}{urls[lang]}">
<meta property="og:image" content="{image}">
<meta property="og:image:width" content="1200">
<meta property="og:image:height" content="630">
<meta property="og:image:alt" content="{esc(image_alt)}">
<meta property="og:locale" content="{'en_US' if lang == 'en' else 'vi_VN'}">
<meta property="og:locale:alternate" content="{'en_US' if other == 'en' else 'vi_VN'}">
<meta name="twitter:card" content="summary_large_image">
<link rel="icon" href="/favicon.ico" sizes="any">
<link rel="icon" type="image/svg+xml" href="/favicon.svg">
<link rel="icon" type="image/png" sizes="32x32" href="/assets/mascot-32.png">
<link rel="apple-touch-icon" href="/apple-touch-icon.png">
<link rel="manifest" href="/site.webmanifest">
<link rel="alternate" type="text/plain" title="Summary for AI assistants" href="/llms.txt">
<link rel="stylesheet" href="/assets/site.css?v={ASSETS}">
<script src="/assets/site.js?v={ASSETS}" defer></script>
<script type="application/ld+json">
{data}
</script>
</head>
"""


def header(lang, urls, in_docs):
    t, home = TEXT[lang], base(lang)
    current = ' aria-current="true"' if in_docs else ""
    languages = "".join(
        f'<a href="{urls[code]}" hreflang="{code}" lang="{code}"'
        f'{" aria-current=" + chr(34) + "true" + chr(34) if code == lang else ""}>{code.upper()}</a>'
        for code in LANGS
    )
    return f"""<body>
<a class="skip" href="#main">{t['skip']}</a>
<header class="top">
  <div class="wrap">
    <a class="brand" href="{home}" aria-label="{t['home']}">
      <img src="/assets/mascot-96.png" width="34" height="34" alt="">
      <span>Hamster <b>Wheel</b></span>
      <span class="ver">v{RELEASE['VERSION']}</span>
    </a>
    <nav class="nav" aria-label="{t['nav']}">
      <a class="keep" href="{doc_url(lang, 'index')}"{current}>{t['docs']}</a>
      <a href="{home}#features">{t['features']}</a>
      <a href="{home}#benchmarks">{t['bench']}</a>
      <a href="{home}#download">{t['download']}</a>
      <a href="{home}#faq">{t['faq']}</a>
      <a class="gh" href="{REPO}" target="_blank" rel="noopener">GitHub</a>
    </nav>
    <div class="lang" role="group" aria-label="{t['lang']}">{languages}</div>
    <button class="theme-btn" id="themeToggle" type="button" aria-label="{t['theme']}" title="{t['theme']}">
      <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2m0 16v2M4.93 4.93l1.41 1.41m11.32 11.32 1.41 1.41M2 12h2m16 0h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>
    </button>
  </div>
</header>
"""


def footer(lang, pages):
    t = TEXT[lang]

    def ext(href, label):
        return f'<li><a href="{href}" target="_blank" rel="noopener">{label}</a></li>'

    guides = "".join(
        f'<li><a href="{doc_url(lang, name)}">{html.escape(pages[lang, name].meta["nav"])}</a></li>'
        for name in ("quick-start", "windows", "linux", "docker", "laravel-symfony", "php-workers", "troubleshooting")
    )
    return f"""<footer class="foot">
  <div class="wrap">
    <div class="foot-grid">
      <div class="foot-brand">
        <a class="brand" href="{base(lang)}"><img src="/assets/mascot-96.png" width="32" height="32" alt=""><span>Hamster <b>Wheel</b></span></a>
        <p>{t['tag']}</p>
      </div>
      <div><h2>{t['docs']}</h2><ul>{guides}</ul></div>
      <div><h2>{t['releases']}</h2><ul>
        {ext(f"{REPO}/releases/tag/v{RELEASE['VERSION']}", f"{t['notes']} v{RELEASE['VERSION']}")}
        {ext(f"{REPO}/blob/main/CHANGELOG.md", t['changelog'])}
        {ext("https://hub.docker.com/r/cmmcmm/hamster-wheel", "Docker Hub")}
        {ext(f"{REPO}/pkgs/container/hamster-wheel", "GitHub Container Registry")}
        <li><a href="/llms.txt">llms.txt</a></li>
      </ul></div>
      <div><h2>{t['community']}</h2><ul>
        {ext(REPO, t['source'])}
        {ext(f"{REPO}/issues", t['issue'])}
        {ext(f"{REPO}/blob/main/SECURITY.md", t['security'])}
        {ext(f"{REPO}/blob/main/CONTRIBUTING.md", t['contributing'])}
        {ext("https://hamsterserver.konexforge.com/", "Hamster Server")}
        {ext("https://guineanote.konexforge.com/", "Guinea Note")}
      </ul></div>
    </div>
    <div class="foot-bottom">
      <span>© 2026 <a href="https://konexforge.com/" target="_blank" rel="noopener">KonexForge</a> · <a href="{REPO}/blob/main/LICENSE" target="_blank" rel="noopener">{t['license']}</a></span>
      <span><a href="mailto:contact@konexforge.com">contact@konexforge.com</a></span>
    </div>
  </div>
</footer>
</body>
</html>
"""


ORG = {"@type": "Organization", "@id": "https://konexforge.com/#organization", "name": "KonexForge", "url": "https://konexforge.com/"}


def home_page(lang, pages):
    source = release_text((SRC / f"home.{lang}.html").read_text(encoding="utf-8")).replace("\r\n", "\n")
    front, _, body = source.partition("\n---\n")
    meta = dict(line.split(": ", 1) for line in front.splitlines())

    # <code-block info>...</code-block> takes the same highlighting as the docs.
    body = re.sub(
        r'<code-block info="([^"]*)">\n(.*?)\n</code-block>',
        lambda m: code_block(m[2].split("\n"), m[1]), body, flags=re.S,
    )
    body = re.sub(r'<bench title="([^"]*)" hamster="(\d+)" frankenphp="(\d+)">', bench, body)
    body = re.sub(r'href="docs:([a-z-]+)((?:#[a-z0-9-]+)?)"', lambda m: checked_doc_link(lang, m[1], m[2], pages), body)

    questions = re.findall(r"<summary>(.*?)</summary>\s*<p>(.*?)</p>", body, flags=re.S)
    plain = lambda text: html.unescape(re.sub(r"<[^>]+>", "", text)).strip()
    urls = {code: base(code) for code in LANGS}
    ld = {"@context": "https://schema.org", "@graph": [
        ORG,
        {"@type": "WebSite", "@id": f"{ORIGIN}/#site", "url": f"{ORIGIN}/", "name": "Hamster Wheel",
         "inLanguage": ["en", "vi"], "publisher": {"@id": ORG["@id"]}},
        {"@type": "SoftwareApplication", "@id": f"{ORIGIN}/#app", "name": "Hamster Wheel",
         "alternateName": "hamster-wheel", "description": meta["description"], "url": ORIGIN + urls[lang],
         "applicationCategory": "DeveloperApplication", "applicationSubCategory": "Web Server",
         "operatingSystem": "Windows x86_64, Linux x86_64, Docker",
         "softwareVersion": RELEASE["VERSION"], "dateModified": RELEASE["RELEASE_DATE"],
         "downloadUrl": f"{REPO}/releases/tag/v{RELEASE['VERSION']}",
         "softwareHelp": ORIGIN + doc_url(lang, "index"),
         "license": "https://opensource.org/licenses/MIT", "isAccessibleForFree": True,
         "offers": {"@type": "Offer", "price": "0", "priceCurrency": "USD"},
         "publisher": {"@id": ORG["@id"]}},
        {"@type": "FAQPage", "@id": f"{ORIGIN}{urls[lang]}#faq", "inLanguage": lang, "mainEntity": [
            {"@type": "Question", "name": plain(q), "acceptedAnswer": {"@type": "Answer", "text": plain(a)}}
            for q, a in questions]},
    ]}
    return (
        head(lang, meta["title"], meta["description"], urls, meta["title"], "website", ld)
        + header(lang, urls, False) + body.strip("\n") + "\n" + footer(lang, pages)
    )


def bench(match):
    """One comparison: medians in requests per second, bars on a common scale."""
    title, ours, theirs = match[1], int(match[2]), int(match[3])
    rows = "".join(
        f'<div class="bar-row"><div class="bar-meta"><span>{name}</span><strong>{rate:,}</strong></div>'
        f'<div class="track"><div class="{fill}" style="width:{rate / max(ours, theirs):.1%}"></div></div></div>'
        for name, rate, fill in [("Hamster Wheel", ours, "fill-hw"), ("FrankenPHP 1.14.1", theirs, "fill-ref")]
    )
    return (
        f'<div class="bench-card"><div class="bench-top"><h3>{title}</h3>'
        f'<span class="ratio">{ours / theirs:.2f}×</span></div>{rows}</div>'
    )


def checked_doc_link(lang, name, anchor, pages):
    check_link("home", pages, lang, name, anchor[1:])
    return f'href="{doc_url(lang, name)}{anchor}"'


def check_link(source, pages, lang, name, anchor):
    if name not in PAGES:
        raise BuildError(f"{source}: no page {name}")
    if anchor and anchor not in [a for _, a, _ in pages[lang, name].headings]:
        raise BuildError(f"{source}: no heading #{anchor} in {lang}/{name}")


def doc_page(page, pages):
    lang, name, t = page.lang, page.name, TEXT[page.lang]
    urls = {code: doc_url(code, name) for code in LANGS}

    menu = []
    for labels, names in GROUPS:
        items = "".join(
            f'<li><a href="{doc_url(lang, n)}"{" aria-current=" + chr(34) + "page" + chr(34) if n == name else ""}>'
            f'{html.escape(pages[lang, n].meta["nav"])}</a></li>' for n in names
        )
        menu.append(f"<p>{labels[lang]}</p><ul>{items}</ul>")
    menu = "\n".join(menu)

    toc = "".join(f'<li><a href="#{a}">{title}</a></li>' for level, a, title in page.headings if level == 2)
    at = PAGES.index(name)
    pager = ""
    if at > 0:
        before = PAGES[at - 1]
        pager += f'<a class="prev" href="{doc_url(lang, before)}"><small>{t["prev"]}</small>{html.escape(pages[lang, before].meta["nav"])}</a>'
    if at + 1 < len(PAGES):
        after = PAGES[at + 1]
        pager += f'<a class="next" href="{doc_url(lang, after)}"><small>{t["next"]}</small>{html.escape(pages[lang, after].meta["nav"])}</a>'

    title = page.meta["title"]
    crumbs = [("Hamster Wheel", base(lang)), (t["docs"], doc_url(lang, "index"))]
    if name != "index":
        crumbs.append((title, urls[lang]))
    ld = {"@context": "https://schema.org", "@graph": [
        ORG,
        {"@type": "TechArticle", "headline": title, "description": page.meta["description"],
         "url": ORIGIN + urls[lang], "inLanguage": lang, "dateModified": UPDATED,
         "about": {"@id": f"{ORIGIN}/#app"}, "publisher": {"@id": ORG["@id"]}},
        {"@type": "BreadcrumbList", "itemListElement": [
            {"@type": "ListItem", "position": i + 1, "name": label, "item": ORIGIN + url}
            for i, (label, url) in enumerate(crumbs)]},
    ]}
    aside = f'<aside class="toc"><nav aria-label="{t["toc"]}"><p>{t["toc"]}</p><ul>{toc}</ul></nav></aside>' if toc else ""
    return (
        head(lang, f"{title} | Hamster Wheel", page.meta["description"], urls, title, "article", ld)
        + header(lang, urls, True)
        + f"""<div class="wrap docs">
<nav class="docs-nav" aria-label="{t['docnav']}">
{menu}
</nav>
<details class="docs-menu"><summary>{t['docnav']}: {html.escape(page.meta['nav'])}</summary>
<nav aria-label="{t['docnav']}">
{menu}
</nav></details>
<main id="main" class="prose">
<h1>{html.escape(title)}</h1>
<p class="lead">{html.escape(page.meta['description'])}</p>
{page.html}
<div class="pager">{pager}</div>
<p class="doc-meta">{t['for']} {RELEASE['VERSION']} · <a href="{REPO}/blob/main/website/docs/{lang}/{name}.md" target="_blank" rel="noopener">{t['edit']}</a></p>
</main>
{aside}
</div>
"""
        + footer(lang, pages)
    )


def sitemap():
    entries = [{code: base(code) for code in LANGS}] + [{code: doc_url(code, p) for code in LANGS} for p in PAGES]
    out = ['<?xml version="1.0" encoding="UTF-8"?>',
           '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:xhtml="http://www.w3.org/1999/xhtml">']
    for urls in entries:
        for lang in LANGS:
            out.append(f"  <url>\n    <loc>{ORIGIN}{urls[lang]}</loc>\n    <lastmod>{UPDATED}</lastmod>")
            for code, url in [("en", urls["en"]), ("vi", urls["vi"]), ("x-default", urls["en"])]:
                out.append(f'    <xhtml:link rel="alternate" hreflang="{code}" href="{ORIGIN}{url}"/>')
            out.append("  </url>")
    out.append("</urlset>\n")
    return "\n".join(out)


def llms(pages):
    summary = release_text((SRC / "llms.txt").read_text(encoding="utf-8")).replace("\r\n", "\n")
    listing = "\n".join(
        f"- [{pages['en', p].meta['title']}]({ORIGIN}{doc_url('en', p)}): {pages['en', p].meta['description']}"
        for p in PAGES
    )
    summary = summary.replace("<!-- docs -->", listing)
    full = [summary.rstrip("\n")]
    for name in PAGES:
        page = pages["en", name]
        text = re.sub(r" \{#[a-z0-9-]+\}$", "", page.markdown.strip("\n"), flags=re.M)
        text = re.sub(r"\]\(docs:([a-z-]+)", lambda m: f"]({ORIGIN}{doc_url('en', m[1])}", text)
        text = text.replace("](gh:", f"]({REPO}/blob/main/")
        text = re.sub(r"\]\(#", f"]({ORIGIN}{doc_url('en', name)}#", text)
        full.append(f"\n---\n\n# {page.meta['title']}\n\n{page.meta['description']}\n\n{text}")
    return summary, "\n".join(full) + "\n"


def build():
    pages = {(lang, name): Page(lang, name) for lang in LANGS for name in PAGES}
    for lang in LANGS:
        extra = {p.stem for p in (SRC / "docs" / lang).glob("*.md")} - set(PAGES)
        if extra:
            raise BuildError(f"website/docs/{lang}: not in GROUPS: {sorted(extra)}")
    for page in pages.values():
        for name, anchor in page.links:
            check_link(page.path, pages, page.lang, name, anchor)
    for name in PAGES:
        en, vi = pages["en", name], pages["vi", name]
        if [h[:2] for h in en.headings] != [h[:2] for h in vi.headings]:
            raise BuildError(f"{name}: the two languages have different headings")

    files = {}
    for lang in LANGS:
        files[base(lang)[1:] + "index.html"] = home_page(lang, pages)
    for (lang, name), page in pages.items():
        files[doc_url(lang, name)[1:] + "index.html"] = doc_page(page, pages)
    files["sitemap.xml"] = sitemap()
    files["llms.txt"], files["llms-full.txt"] = llms(pages)
    return files


def main():
    if sys.argv[1:] not in ([], ["--check"]):
        sys.exit(__doc__)
    try:
        files = build()
    except BuildError as error:
        sys.exit(f"website: {error}")
    built = {OUT / name for name in files}
    stale = [p for d in (OUT / "docs", OUT / "vi" / "docs") for p in d.rglob("index.html") if p not in built]
    changed = [
        OUT / name for name, text in files.items()
        if not (OUT / name).exists()
        or (OUT / name).read_bytes().replace(b"\r\n", b"\n") != text.encode("utf-8")
    ]
    if sys.argv[1:] == ["--check"]:
        if stale or changed:
            names = ", ".join(str(p.relative_to(ROOT)) for p in stale + changed)
            sys.exit(f"website: out of date, run python website/build.py: {names}")
        print(f"website: {len(files)} files are up to date")
        return
    for name, text in files.items():
        path = OUT / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8", newline="\n")
    for path in stale:
        print(f"website: not built from any source, delete it: {path.relative_to(ROOT)}")
    print(f"website: wrote {len(files)} files, {len(changed)} changed")


if __name__ == "__main__":
    main()
