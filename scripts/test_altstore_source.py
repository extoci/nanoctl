import pathlib
import plistlib
import sys
import tempfile
import unittest
import zipfile

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from altstore_source import KEEP, read_app, source

BASE = "https://github.com/extoci/nanoctl/releases/download"


def info(build, name):
    return {
        "CFBundleIdentifier": "ai.nanoctl.viewer",
        "CFBundleShortVersionString": "3.1.0",
        "CFBundleVersion": build,
        "NanoctlVersion": name,
        "MinimumOSVersion": "17.0",
        "NSLocalNetworkUsageDescription": "Connect.",
    }


def add(build, name, previous=None):
    url = f"{BASE}/v{name}/nanoctl-ios.ipa"
    return source(info(build, name), 5, url, "2026-12-30", "alpha", previous)


class AltStoreSource(unittest.TestCase):
    def test_reads_the_app_inside_the_ipa(self):
        with tempfile.TemporaryDirectory() as folder:
            path = pathlib.Path(folder) / "app.ipa"
            with zipfile.ZipFile(path, "w") as ipa:
                ipa.writestr("Payload/Nanoctl.app/Frameworks/X.framework/Info.plist", b"wrong")
                data = plistlib.dumps(info("7", "3.1.0-alpha.3"), fmt=plistlib.FMT_BINARY)
                ipa.writestr("Payload/Nanoctl.app/Info.plist", data)
            self.assertEqual(read_app(path)["CFBundleVersion"], "7")

    def test_alphas_with_the_same_version_differ_by_build_newest_first(self):
        result = add("8", "3.1.0-alpha.3", add("7", "3.1.0-alpha.2"))
        versions = result["apps"][0]["versions"]
        self.assertEqual([v["buildVersion"] for v in versions], ["8", "7"])
        self.assertEqual({v["version"] for v in versions}, {"3.1.0"})
        self.assertEqual(versions[0]["marketingVersion"], "3.1.0-alpha.3")

    def test_lists_exactly_the_privacy_texts_of_the_app(self):
        permissions = add("7", "3.1.0-alpha.2")["apps"][0]["appPermissions"]
        self.assertEqual(permissions["privacy"], {"NSLocalNetworkUsageDescription": "Connect."})

    def test_a_repeated_release_replaces_itself_and_old_ones_drop_out(self):
        result = None
        for build in range(KEEP + 5):
            result = add(str(build), f"3.1.0-alpha.{build}", result)
        result = add("99", f"3.1.0-alpha.{KEEP + 4}", result)
        versions = result["apps"][0]["versions"]
        self.assertEqual(len(versions), KEEP)
        self.assertEqual([v["buildVersion"] for v in versions[:2]], ["99", str(KEEP + 3)])


if __name__ == "__main__":
    unittest.main()
