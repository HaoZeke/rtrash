"""Sphinx configuration for the rtrash project site (Shibuya theme)."""

from __future__ import annotations

import os
import sys
from pathlib import Path

# Repo root on sys.path only if we ever autodoc Rust via other means.
_DOCS = Path(__file__).resolve().parent
_ROOT = _DOCS.parent.parent

project = "rtrash"
copyright = "2026, Rohit Goswami"
author = "Rohit Goswami"
release = "0.1.5"
version = "0.1"

extensions = [
    "sphinx.ext.autodoc",
    "sphinx_copybutton",
    "sphinx_design",
    "sphinx_sitemap",
]

templates_path = ["_templates"]
exclude_patterns: list[str] = []

html_theme = "shibuya"
html_baseurl = "https://rtrash.rgoswami.me/"
sitemap_url_scheme = "{link}"
sitemap_locales = [None]
sitemap_excludes = ["search.html", "genindex.html", "404.html"]
html_static_path = ["_static"]
html_extra_path = ["extra"]
html_favicon = "_static/favicon.svg"
html_logo = "_static/logo.svg"
html_title = "rtrash"
html_css_files = ["custom.css"]

html_context = {
    "source_type": "github",
    "source_user": "HaoZeke",
    "source_repo": "rtrash",
    "source_version": "main",
    "source_docs_path": "/docs/orgmode/",
}

html_theme_options = {
    "accent_color": "teal",
    # Wordmark variants: light nav uses html_logo; dark uses logo_dark when theme supports it.
    "light_logo": "_static/logo.svg",
    "dark_logo": "_static/logo-dark.svg",
    "github_url": "https://github.com/HaoZeke/rtrash",
    "nav_links": [
        {"title": "Get started", "url": "getting-started"},
        {"title": "Architecture", "url": "architecture"},
        {"title": "Benchmarks", "url": "benchmarks"},
        {"title": "Python", "url": "bindings"},
    ],
}

# Avoid requiring a network for intersphinx during offline builds.
intersphinx_mapping: dict = {}

# Copybutton: skip prompts in console blocks
copybutton_prompt_text = r">>> |\.\.\. |\$ |In \[\d*\]: | {2,5}\.\.\.: | {5,8}: "
copybutton_prompt_is_regexp = True


def _link_org_chapter(app, pagename, templatename, context, doctree):
    """Point the edit link at the chapter, omitting generated reference pages."""
    chapter = Path(app.srcdir).parent / "orgmode" / f"{pagename}.org"
    if context.get("page_source_suffix"):
        context["page_source_suffix"] = ".org" if chapter.is_file() else None


def _page_metadata(app, pagename, templatename, context, doctree):
    """Populate canonical URL, preview card, and per-page description metadata."""
    from docutils import nodes

    meta = dict(context.get("meta") or {})
    if pagename == "index":
        context["pageurl"] = html_baseurl
    if not meta.get("cover") and not meta.get("image"):
        meta["cover"] = html_baseurl + "_static/preview.png"
    if not meta.get("description"):
        summary = (
            "Native Rust FreeDesktop trash CLI and Python bindings with "
            "rm-compatible put, full trash-cli suite, and fast parallel empty."
        )
        if pagename != "index" and doctree is not None:
            for node in doctree.findall(nodes.paragraph):
                text = " ".join(node.astext().split())
                if len(text) >= 45:
                    summary = (
                        text if len(text) <= 158 else text[:155].rsplit(" ", 1)[0] + "..."
                    )
                    break
        meta["description"] = summary
    context["meta"] = meta


def _write_sota_well_known(app, exception):
    if exception is not None or app.builder.name != "html":
        return
    import hashlib
    import json

    out = Path(app.outdir)
    base = "https://rtrash.rgoswami.me"
    skill_slug = "rtrash"
    skill_desc = (
        "Navigate rtrash documentation for the native Rust FreeDesktop trash "
        "CLI, rm-compatible put, trash-cli suite, and Python bindings."
    )
    skill_md = (
        "---\n"
        f"name: {skill_slug}\n"
        f"description: {skill_desc}\n"
        "---\n\n"
        "# rtrash Documentation\n\n"
        f"- Canonical docs: {base}/\n"
        "- Source repository: https://github.com/HaoZeke/rtrash\n"
        f"- Concise Markdown index: {base}/llms.txt\n"
        f"- Sitemap: {base}/sitemap.xml\n"
        f"- Security contact (RFC 9116): {base}/.well-known/security.txt\n\n"
        "## Content negotiation\n\n"
        f"Request `{base}/` with `Accept: text/markdown` for Markdown output.\n"
    )
    well_known = out / ".well-known" / "agent-skills"
    skill_dir = well_known / skill_slug
    skill_dir.mkdir(parents=True, exist_ok=True)
    skill_path = skill_dir / "SKILL.md"
    skill_path.write_text(skill_md, encoding="utf-8")
    digest = hashlib.sha256(skill_path.read_bytes()).hexdigest()
    payload = {
        "$schema": "https://schemas.agentskills.io/discovery/0.2.0/schema.json",
        "skills": [
            {
                "name": skill_slug,
                "type": "skill-md",
                "description": skill_desc,
                "url": f"{base}/.well-known/agent-skills/{skill_slug}/SKILL.md",
                "digest": f"sha256:{digest}",
            }
        ],
    }
    (well_known / "index.json").write_text(
        json.dumps(payload, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )
    (out / ".well-known" / "security.txt").write_text(
        "-----BEGIN PGP SIGNED MESSAGE-----\n"
        "Hash: SHA512\n"
        "\n"
        "Contact: mailto:rgoswami@ieee.org\n"
        "Expires: 2027-12-31T23:59:59Z\n"
        "Encryption: openpgp4fpr:74b1f67d8e43a94a755407689ccce36402cb49a6\n"
        "Preferred-Languages: en\n"
        "Canonical: https://rtrash.rgoswami.me/.well-known/security.txt\n"
        "\n"
        "-----BEGIN PGP SIGNATURE-----\n"
        "\n"
        "iHUEARYKAB0WIQTLWnIjE7Jxfx+YNxaG0nKo6W94UwUCazc5DAAKCRCG0nKo6W94\n"
        "U+74AP91n9T63mLdvI/FtAjzpVkKAEUegH2CPzeYORXvvmVBKAEAitqnbMctR5Pl\n"
        "kIowU7vkcztgl86ugIWEuQ4E4N4RKgw=\n"
        "=CIXZ\n"
        "-----END PGP SIGNATURE-----\n",
        encoding="utf-8",
    )


def setup(app):
    app.connect("html-page-context", _page_metadata, priority=450)
    app.connect("html-page-context", _link_org_chapter)
    app.connect("build-finished", _write_sota_well_known)
