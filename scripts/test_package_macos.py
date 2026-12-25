import importlib.util
from pathlib import Path
import plistlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location("package_macos", Path(__file__).with_name("package-macos.py"))
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)

class PackageTests(unittest.TestCase):
    def test_bundle_handles_documents_and_authenticated_finder_scheme(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            (root / "smartzip").write_bytes(b"cli")
            binary = root / "source"
            binary.write_bytes(b"test executable")
            from test_package_native_runtime import fixture_runtime
            fixture_runtime(root, platform="darwin")
            target = root / "SmartZip.app"
            module.package(binary, target, sign=False)
            with (target / "Contents/Info.plist").open("rb") as file:
                info = plistlib.load(file)
            self.assertEqual(info["CFBundleIdentifier"], "org.smartzip.SmartZip")
            self.assertEqual(info["CFBundleURLTypes"][0]["CFBundleURLSchemes"], ["smartzip"])
            self.assertEqual({ext for item in info["CFBundleDocumentTypes"] for ext in item["CFBundleTypeExtensions"]}, {"zip", "7z", "rar", "tar", "gz", "bz2", "xz", "zst"})
            self.assertTrue((target / "Contents/Resources" / info["CFBundleIconFile"]).read_bytes().startswith(b"icns"))
            self.assertTrue(all(item["LSHandlerRank"] == "Alternate" for item in info["CFBundleDocumentTypes"]))
            self.assertEqual((target / "Contents/Resources/licenses/NotoSansCJK-OFL.txt").read_bytes(),
                             (module.ROOT / "resources/fonts/OFL.txt").read_bytes())
            self.assertTrue((target / "Contents/Resources/licenses/7zip/License.txt").is_file())
            self.assertTrue((target / "Contents/Resources/7zip-source.tar.xz").is_file())
            self.assertEqual({p.name for p in (target / "Contents/MacOS/lib").iterdir()}, {"7z.dylib"})
            executable = target / "Contents/MacOS/smartzip-gui"
            self.assertTrue((target / "Contents/MacOS/lib/7z.dylib").is_file())
            self.assertTrue((target / "Contents/MacOS/smartzip-archive-worker").is_file())
            self.assertEqual(executable.with_name("smartzip").read_bytes(), b"cli")
            self.assertFalse(executable.is_symlink())
            self.assertEqual(executable.read_bytes(), binary.read_bytes())
            binary.write_bytes(b"new version")
            module.package(binary, target, sign=False)
            self.assertEqual(executable.read_bytes(), b"new version")

    def test_missing_cli_does_not_publish_a_gui_only_bundle(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            gui = root / "smartzip-gui"
            gui.write_bytes(b"test")
            target = root / "SmartZip.app"
            with self.assertRaisesRegex(ValueError, "CLI"):
                module.package(gui, target, sign=False)
            self.assertFalse(target.exists())

    def test_unknown_existing_directory_is_preserved(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            (root / "smartzip").write_bytes(b"cli")
            binary = root / "source"
            binary.write_bytes(b"test")
            from test_package_native_runtime import fixture_runtime
            fixture_runtime(root, platform="darwin")
            target = root / "SmartZip.app"
            target.mkdir()
            (target / "user-file").write_text("preserve")
            with self.assertRaises(ValueError):
                module.package(binary, target, sign=False)
            self.assertEqual((target / "user-file").read_text(), "preserve")

if __name__ == "__main__":
    unittest.main()
