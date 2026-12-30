#!/usr/bin/env python3
"""Write an AltStore and SideStore source for a released iPhone app.

Everything they compare comes from the .ipa itself, because they refuse an app that differs from
its source. Alphas share one version number, so the build number is what tells them apart.
"""

import argparse
import json
import os
import plistlib
import re
import zipfile

RAW = "https://raw.githubusercontent.com/extoci/nanoctl"
KEEP = 10


def read_app(path):
    with zipfile.ZipFile(path) as ipa:
        name = next(n for n in ipa.namelist() if re.fullmatch(r"Payload/[^/]+\.app/Info\.plist", n))
        return plistlib.loads(ipa.read(name))


def source(info, size, url, date, channel, previous):
    entry = {
        "version": info["CFBundleShortVersionString"],
        "buildVersion": info["CFBundleVersion"],
        "marketingVersion": info.get("NanoctlVersion", info["CFBundleShortVersionString"]),
        "date": date,
        "localizedDescription": f"See {url.replace('/download/', '/tag/').rsplit('/', 1)[0]}",
        "downloadURL": url,
        "size": size,
        "minOSVersion": info["MinimumOSVersion"],
    }
    # The first entry is the newest. Publishing the same release again replaces its entry.
    old = previous["apps"][0]["versions"] if previous else []
    versions = [entry] + [v for v in old if v["downloadURL"] != url]
    title = "nanoctl" if channel == "stable" else "nanoctl alpha"
    icon = f"{RAW}/master/apps/ios/Nanoctl/Assets.xcassets/AppIcon.appiconset/AppIcon.png"
    return {
        "name": title,
        "identifier": f"ai.nanoctl.source.{channel}",
        "subtitle": "Lightweight, fast remote control and gaming.",
        "iconURL": icon,
        "website": "https://github.com/extoci/nanoctl",
        "apps": [
            {
                "name": title,
                "bundleIdentifier": info["CFBundleIdentifier"],
                "developerName": "extoci",
                "subtitle": "Lightweight, fast remote control and gaming.",
                "localizedDescription": "See and control your Mac or Windows computer over Tailscale. "
                "Install nanoctl on the computer first.",
                "iconURL": icon,
                "category": "utilities",
                "versions": versions[:KEEP],
                "appPermissions": {
                    "entitlements": [],
                    "privacy": {k: v for k, v in info.items() if k.endswith("UsageDescription")},
                },
            }
        ],
        "news": [],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ipa")
    parser.add_argument("--url", required=True, help="where the .ipa can be downloaded")
    parser.add_argument("--date", required=True, help="release date, ISO 8601")
    parser.add_argument("--channel", required=True, choices=["stable", "alpha"])
    parser.add_argument("--file", required=True, help="source to create or add this release to")
    args = parser.parse_args()
    previous = None
    if os.path.exists(args.file):
        with open(args.file, encoding="utf-8") as file:
            previous = json.load(file)
    size = os.path.getsize(args.ipa)
    result = source(read_app(args.ipa), size, args.url, args.date, args.channel, previous)
    with open(args.file, "w", encoding="utf-8") as file:
        json.dump(result, file, indent=2, ensure_ascii=False)
        file.write("\n")


if __name__ == "__main__":
    main()
