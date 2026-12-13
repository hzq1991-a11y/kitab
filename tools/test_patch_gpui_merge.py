# SPDX-License-Identifier: AGPL-3.0-or-later
"""Differential test for the v1.10.0 GPUI patch merge (no Cargo or network).

Run after generating vendor/gpui-0.2.2:
    python -B tools/test_patch_gpui_merge.py \
        --upstream-script ../kitab-upstream-v1.10.0/tools/patch_gpui.py \
        --local-script ../kitab/tools/patch_gpui.py

The reference scripts are read-only inputs. The test independently generates the
upstream vendor into a fresh temporary directory, replays the original six local
patches and the image feature patch there, substitutes the explicit D96 hand
cursor override, and compares every file with the merged script's existing
output. The upstream Python AST (apart from that hand override), six original
patch definitions and their dependency order must remain unchanged. Image keeps
every default decoder and Rayon while removing AVIF encoding.
"""
import argparse
import ast
import importlib.util
import pathlib
import tempfile
import tomllib
from unittest.mock import patch


LOCAL_PATCHES = (
    "shared_texture_patch",
    "mask_page_patch",
    "native_image_patch",
    "atlas_budget_patch",
    "atlas_usage_patch",
    "atlas_frame_patch",
)
MANIFEST_PATCH = "image_features_patch"
ICU_PATCH = "icu_strlen_patch"
ALLOWED_PATCHES = (*LOCAL_PATCHES, MANIFEST_PATCH, ICU_PATCH)
SCRIPT = pathlib.Path(__file__).with_name("patch_gpui.py")


def load_script(path: pathlib.Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise AssertionError(f"cannot load patch script: {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def parse(path: pathlib.Path) -> ast.Module:
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def is_patch_call(statement: ast.stmt) -> bool:
    return (
        isinstance(statement, ast.Expr)
        and isinstance(statement.value, ast.Call)
        and isinstance(statement.value.func, ast.Name)
        and statement.value.func.id in ALLOWED_PATCHES
    )


def check_image_patch(module, registry: pathlib.Path) -> None:
    source = (registry / "Cargo.toml").read_text(encoding="utf-8")
    original = tomllib.loads(source)
    calls = []
    with patch.object(module, "edit", side_effect=lambda rel, pairs: calls.append((rel, pairs))):
        module.image_features_patch()
    assert len(calls) == 1 and calls[0][0] == "Cargo.toml", "image patch touched another file"
    assert len(calls[0][1]) == 1, "image patch must replace exactly one dependency block"
    old, new = calls[0][1][0]
    assert source.count(old) == 1, "image patch requires one unique upstream manifest anchor"
    result = tomllib.loads(source.replace(old, new, 1))
    image = result["dependencies"]["image"]
    formats = {
        "bmp", "dds", "exr", "ff", "gif", "hdr", "ico", "jpeg",
        "png", "pnm", "qoi", "tga", "tiff", "webp", "rayon",
    }
    definition = tomllib.loads(
        (registry.parent / "image-0.25.10" / "Cargo.toml").read_text(encoding="utf-8")
    )["features"]
    assert set(definition["default"]) == {"rayon", "default-formats"}
    assert set(definition["default-formats"]) - {"avif"} | {"rayon"} == formats
    assert image["default-features"] is False
    assert set(image["features"]) == formats and len(image["features"]) == len(formats)
    # Preserve the version and every other dependency/manifest field exactly.
    result["dependencies"]["image"] = {
        key: value for key, value in image.items() if key not in {"features", "default-features"}
    }
    assert result == original, "image patch changes unrelated manifest data"
    print("PASS image manifest: all 14 non-AVIF formats + Rayon; other TOML unchanged")


def check_source_merge(upstream: pathlib.Path, local: pathlib.Path) -> None:
    merged_tree = parse(SCRIPT)
    upstream_tree = parse(upstream)
    local_tree = parse(local)
    merged_functions = {
        node.name: node for node in merged_tree.body if isinstance(node, ast.FunctionDef)
    }
    local_functions = {
        node.name: node for node in local_tree.body if isinstance(node, ast.FunctionDef)
    }
    for name in LOCAL_PATCHES:
        assert ast.dump(merged_functions[name]) == ast.dump(local_functions[name]), (
            f"local patch changed: {name}"
        )
    main = merged_functions["main"]
    calls = [
        node.value.func.id
        for node in main.body
        if isinstance(node, ast.Expr)
        and isinstance(node.value, ast.Call)
        and isinstance(node.value.func, ast.Name)
    ]
    start = calls.index("zed_backports") + 1
    assert tuple(calls[start : start + len(LOCAL_PATCHES)]) == LOCAL_PATCHES, (
        "local patch dependency order changed"
    )
    assert all(calls.count(name) == 1 for name in ALLOWED_PATCHES), (
        "local patch must run exactly once"
    )
    copy_index = next(
        index for index, node in enumerate(main.body)
        if isinstance(node, ast.Expr)
        and isinstance(node.value, ast.Call)
        and isinstance(node.value.func, ast.Attribute)
        and isinstance(node.value.func.value, ast.Name)
        and node.value.func.value.id == "shutil"
        and node.value.func.attr == "copytree"
    )
    image_call = main.body[copy_index + 1]
    assert is_patch_call(image_call) and image_call.value.func.id == MANIFEST_PATCH, (
        "image manifest patch must run immediately after copying the fresh upstream vendor"
    )
    main.body = [node for node in main.body if not is_patch_call(node)]
    merged_tree.body = [
        node
        for node in merged_tree.body
        if not (isinstance(node, ast.FunctionDef) and node.name in ALLOWED_PATCHES)
    ]
    # D96 intentionally replaces the upstream system-hand fallback with two
    # embedded grab cursors and immediate shape application. Everything else
    # in the upstream script must still compare byte-for-byte at AST level.
    upstream_hand = next(
        node for node in upstream_tree.body
        if isinstance(node, ast.FunctionDef) and node.name == "hand_cursor_patch"
    )
    merged_tree.body = [
        upstream_hand if isinstance(node, ast.FunctionDef) and node.name == "hand_cursor_patch"
        else node for node in merged_tree.body
    ]
    merged_tree.body[0].value.value = merged_tree.body[0].value.value.replace(
        "  Hands   Windows: distinct embedded open/closed hands for grab gestures, with\n"
        "          shape changes applied immediately after layout or mouse release.",
        "  Hands   Windows: CursorStyle::OpenHand and ClosedHand (the hand tool, dragging\n"
        "          a page or a row) were the arrow, Windows having no grab cursors.\n"
        "          They are the system's hand now.",
    )
    # D96 also replaces the ICU length call with a bounded terminator scan, so
    # icuuc.dll stops being a load-time import; the header says so.
    merged_tree.body[0].value.value = merged_tree.body[0].value.value.replace(
        "  ICU     Windows: the taskbar Jump List measured one shell description with\n"
        "          Windows' ICU u_strlen, so icuuc.dll became a load-time dependency\n"
        "          although nothing else needs it, and Windows only ships it from\n"
        "          version 10 1703 on. Kitab finds the terminator itself (D96).\n",
        "",
    )
    assert ast.dump(merged_tree) == ast.dump(upstream_tree), (
        "merged script differs beyond the six local patches, image patch, hand and ICU overrides"
    )
    upstream_functions = sum(isinstance(node, ast.FunctionDef) for node in upstream_tree.body)
    print(
        f"PASS source merge: {upstream_functions} upstream functions, 6 local patches, "
        "hand and ICU overrides"
    )


def check_generated(upstream_path: pathlib.Path, local_path: pathlib.Path, vendor: pathlib.Path) -> None:
    assert vendor.is_dir(), f"generate the merged vendor first: {vendor}"
    upstream = load_script(upstream_path, "kitab_gpui_upstream_test")
    local = load_script(local_path, "kitab_gpui_local_test")
    merged = load_script(SCRIPT, "kitab_gpui_merged_test")
    with patch.object(
        merged,
        "download_copy",
        side_effect=AssertionError("gpui-0.2.2 must exist in the local Cargo registry"),
    ):
        registry = merged.registry_copy()
    check_image_patch(merged, registry)
    # Nothing in the reference generation may download or touch either input's
    # vendor. The X11 dependency was already generated by the real command; its
    # generator is included in the complete upstream AST comparison above.
    anchors = 0
    with tempfile.TemporaryDirectory(prefix="kitab-gpui-merge-test-") as temporary:
        expected = pathlib.Path(temporary).resolve() / "gpui-0.2.2"
        assert not expected.exists(), f"reference output must be fresh: {expected}"
        upstream.DEST = expected
        local.DEST = expected

        def checked_edit(rel, pairs):
            nonlocal anchors
            text = (expected / rel).read_text(encoding="utf-8")
            for old, new in pairs:
                count = text.count(old)
                assert count == 1, f"{rel}: expected one patch anchor, found {count}: {old[:80]!r}"
                text = text.replace(old, new, 1)
                anchors += 1
            # Use the reference implementation for the actual write.
            original_edit(rel, pairs)

        original_edit = upstream.edit
        with patch.object(upstream, "registry_copy", return_value=registry), patch.object(
            upstream, "xim_ctext_fix"
        ), patch.object(upstream, "edit", checked_edit), patch.object(local, "edit", checked_edit), patch.object(
            upstream, "hand_cursor_patch", local.hand_cursor_patch
        ):
            upstream.main()
            for name in LOCAL_PATCHES:
                getattr(local, name)()
            local.image_features_patch()
            local.icu_strlen_patch()

        expected_files = {
            path.relative_to(expected): path for path in expected.rglob("*") if path.is_file()
        }
        actual_files = {
            path.relative_to(vendor): path for path in vendor.rglob("*") if path.is_file()
        }
        assert actual_files.keys() == expected_files.keys(), (
            f"generated file set differs: missing={expected_files.keys() - actual_files.keys()}, "
            f"extra={actual_files.keys() - expected_files.keys()}"
        )
        changed = [
            str(rel)
            for rel, path in expected_files.items()
            if path.read_bytes() != actual_files[rel].read_bytes()
        ]
        if changed:
            import difflib
            for rel in changed:
                exp = expected_files[pathlib.Path(rel)].read_text(encoding="utf-8")
                act = actual_files[pathlib.Path(rel)].read_text(encoding="utf-8")
                print("".join(list(difflib.unified_diff(
                    exp.splitlines(True), act.splitlines(True), "expected", "vendor", n=6
                ))[:60]))
        assert not changed, f"generated vendor differs from upstream + original local patches: {changed}"
        print(f"PASS generated vendor: {len(expected_files)} identical files; {anchors} unique patch anchors")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--upstream-script", type=pathlib.Path, required=True)
    parser.add_argument("--local-script", type=pathlib.Path, required=True)
    parser.add_argument(
        "--vendor", type=pathlib.Path, default=SCRIPT.parent.parent / "vendor" / "gpui-0.2.2"
    )
    args = parser.parse_args()
    check_source_merge(args.upstream_script.resolve(), args.local_script.resolve())
    check_generated(args.upstream_script.resolve(), args.local_script.resolve(), args.vendor.resolve())


if __name__ == "__main__":
    main()
