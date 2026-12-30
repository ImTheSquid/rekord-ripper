#!/usr/bin/env python3
"""Update updates/appcast.xml for a notarized RekordRipper.zip release."""

from __future__ import annotations

import argparse
import email.utils
import html
import os
import plistlib
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from pathlib import Path

SPARKLE_NS = "http://www.andymatuschak.org/xml-namespaces/sparkle"
DC_NS = "http://purl.org/dc/elements/1.1/"

ET.register_namespace("sparkle", SPARKLE_NS)
ET.register_namespace("dc", DC_NS)


def sp(tag: str) -> str:
    return f"{{{SPARKLE_NS}}}{tag}"


def sign_archive(sign_update: str, archive: Path, account: str) -> tuple[str, int]:
    proc = subprocess.run(
        [sign_update, "--account", account, str(archive)],
        check=True,
        capture_output=True,
        text=True,
    )
    out = proc.stdout.strip()
    sig_match = re.search(r'sparkle:edSignature="([^"]+)"', out)
    len_match = re.search(r'length="(\d+)"', out)
    if not sig_match or not len_match:
        raise RuntimeError(f"unexpected sign_update output: {out!r}")
    return sig_match.group(1), int(len_match.group(1))


def _format_inline(text: str) -> str:
    escaped = html.escape(text)
    escaped = re.sub(r"`([^`]+)`", r"<code>\1</code>", escaped)
    escaped = re.sub(r"\*\*([^*]+)\*\*", r"<strong>\1</strong>", escaped)
    return escaped


def markdown_notes_to_html(text: str) -> str:
    lines = [line.strip() for line in text.strip().splitlines() if line.strip()]
    if not lines:
        return ""
    blocks: list[str] = []
    items: list[str] = []

    def flush_items() -> None:
        nonlocal items
        if items:
            blocks.append("<ul>\n" + "\n".join(items) + "\n</ul>")
            items = []

    for line in lines:
        heading = re.match(r"^(#{1,4})\s+(.*)$", line)
        if heading:
            flush_items()
            level = min(4, max(2, len(heading.group(1))))
            blocks.append(f"<h{level}>{_format_inline(heading.group(2).strip())}</h{level}>")
            continue
        if line.startswith(("- ", "* ")):
            line = line[2:].strip()
        items.append(f"<li>{_format_inline(line)}</li>")
    flush_items()
    return "\n".join(blocks)


def load_or_create_feed(path: Path, repo: str) -> tuple[ET.ElementTree, ET.Element]:
    if path.exists():
        tree = ET.parse(path)
        root = tree.getroot()
        channel = root.find("channel")
        if channel is None:
            raise RuntimeError(f"{path} is missing <channel>")
        link_el = channel.find("link")
        if link_el is not None:
            link_el.text = f"https://github.com/{repo}"
        return tree, channel

    rss = ET.Element("rss", {"version": "2.0"})
    channel = ET.SubElement(rss, "channel")
    ET.SubElement(channel, "title").text = "Rekord Ripper"
    ET.SubElement(channel, "link").text = f"https://github.com/{repo}"
    ET.SubElement(channel, "description").text = "Most recent releases of Rekord Ripper."
    ET.SubElement(channel, "language").text = "en"
    return ET.ElementTree(rss), channel


def build_item(
    *,
    short_version: str,
    bundle_version: str,
    bundle_id: str,
    min_os: str,
    repo: str,
    archive_name: str,
    ed_signature: str,
    length: int,
    pub_date: str,
    notes_html: str,
) -> ET.Element:
    item = ET.Element("item")
    ET.SubElement(item, "title").text = f"Version {short_version}"
    ET.SubElement(item, "pubDate").text = pub_date
    ET.SubElement(item, sp("version")).text = bundle_version
    ET.SubElement(item, sp("shortVersionString")).text = short_version
    ET.SubElement(item, sp("minimumSystemVersion")).text = min_os
    ET.SubElement(item, sp("hardwareRequirements")).text = "arm64"
    # Release notes are embedded inline in <description> because SURequireSignedFeed
    # requires external sparkle:releaseNotesLink pages to carry an EdDSA signature.
    if notes_html:
        ET.SubElement(item, "description").text = notes_html
    ET.SubElement(
        item,
        "enclosure",
        {
            "url": f"https://github.com/{repo}/releases/download/v{short_version}/{archive_name}",
            "length": str(length),
            "type": "application/octet-stream",
            sp("edSignature"): ed_signature,
        },
    )
    return item


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--appcast", default="updates/appcast.xml", type=Path)
    parser.add_argument("--plist", default="macos/app/Resources/Info.plist", type=Path)
    parser.add_argument("--zip", dest="archive", default="target/macos/RekordRipper-macos-arm64.zip", type=Path)
    parser.add_argument("--sign-update", default="sign_update")
    parser.add_argument("--account", default=os.environ.get("SPARKLE_KEYCHAIN_ACCOUNT", "alluja"))
    parser.add_argument("--repo", default="Alluja-LLC/rekord-ripper")
    parser.add_argument("--notes-file", type=Path)
    parser.add_argument("--ed-signature")
    parser.add_argument("--length", type=int)
    args = parser.parse_args()

    with args.plist.open("rb") as f:
        plist = plistlib.load(f)

    short_version = str(plist["CFBundleShortVersionString"])
    bundle_version = str(plist["CFBundleVersion"])
    bundle_id = str(plist["CFBundleIdentifier"])
    min_os = str(plist.get("LSMinimumSystemVersion", "14.0"))

    if args.ed_signature and args.length is not None:
        ed_signature, length = args.ed_signature, args.length
    else:
        if not args.archive.is_file():
            raise SystemExit(f"error: archive not found: {args.archive}")
        ed_signature, length = sign_archive(args.sign_update, args.archive, args.account)

    notes_html = ""
    if args.notes_file and args.notes_file.is_file():
        notes_html = markdown_notes_to_html(args.notes_file.read_text(encoding="utf-8"))

    tree, channel = load_or_create_feed(args.appcast, args.repo)

    # Sparkle 2.11+ expects <sparkle:bundleIdentifier> on <channel>.
    bundle_el = channel.find(sp("bundleIdentifier"))
    if bundle_el is None:
        bundle_el = ET.Element(sp("bundleIdentifier"))
        insert_bundle_at = 0
        for idx, child in enumerate(channel):
            if child.tag == "item":
                break
            insert_bundle_at = idx + 1
        channel.insert(insert_bundle_at, bundle_el)
    bundle_el.text = bundle_id

    # Remove any existing entry for this version so re-running is idempotent.
    for existing in list(channel.findall("item")):
        ver = existing.find(sp("version"))
        short = existing.find(sp("shortVersionString"))
        if (ver is not None and ver.text == bundle_version) or (
            short is not None and short.text == short_version
        ):
            channel.remove(existing)

    pub_date = email.utils.format_datetime(datetime.now(timezone.utc), usegmt=True)
    new_item = build_item(
        short_version=short_version,
        bundle_version=bundle_version,
        bundle_id=bundle_id,
        min_os=min_os,
        repo=args.repo,
        archive_name=args.archive.name,
        ed_signature=ed_signature,
        length=length,
        pub_date=pub_date,
        notes_html=notes_html,
    )

    # Insert right before the first existing <item>, or at the end of <channel>.
    insert_at = len(channel)
    for idx, child in enumerate(channel):
        if child.tag == "item":
            insert_at = idx
            break
    channel.insert(insert_at, new_item)

    ET.indent(tree, space="  ")
    args.appcast.parent.mkdir(parents=True, exist_ok=True)
    xml_body = ET.tostring(tree.getroot(), encoding="unicode", xml_declaration=False)
    # Ensure xmlns:dc is preserved on the root even when no dc: element is present.
    if 'xmlns:dc=' not in xml_body.splitlines()[0]:
        xml_body = xml_body.replace(
            '<rss ',
            f'<rss xmlns:dc="{DC_NS}" ',
            1,
        )
    args.appcast.write_text('<?xml version="1.0" encoding="utf-8"?>\n' + xml_body + "\n", encoding="utf-8")
    if not (args.ed_signature and args.length is not None):
        subprocess.run(
            [args.sign_update, "--account", args.account, str(args.appcast)],
            check=True,
        )
        subprocess.run(
            [args.sign_update, "--account", args.account, "--verify", str(args.appcast)],
            check=True,
        )
    print(f"updated and signed {args.appcast} for v{short_version} ({length} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
