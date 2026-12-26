"""Build a read-only, versioned asset mirror from already verified Desktop packages."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import struct
import tempfile
import zipfile

ARCHIVES = {
    "win32": ("win32-x64", "windows-x64.msix", "app/resources/ion-dist.asar"),
    "darwin": ("darwin-arm64", "macos-universal.zip", "Claude.app/Contents/Resources/ion-dist.asar"),
}
STATIC_PATH = re.compile(
    r"(?:(?:assets|audio|images|i18n|monaco-workers)/(?:[\w.-]+/)*[\w.-]+\."
    r"(?:m?js|wasm|css|json|woff2?|otf|ttf|png|jpe?g|webp|gif|avif|svg|ico|mp3|wav|ogg|mov|webm)"
    r"|(?:client-shell-v1|frame-(?:connect|manage|shell))\.html|favicon(?:-internal|-staging)?\.ico"
    r"|photo-tags-worker\.js|scc\.json|third-party-notices\.txt)", re.ASCII
)


def digest(stream):
    result = hashlib.sha256()
    for chunk in iter(lambda: stream.read(1024 * 1024), b""):
        result.update(chunk)
    return result.hexdigest()


def resources(archive, length):
    header, json_size = struct.unpack("<4xI4xI", archive.read(16))
    start = header + 8
    if not 0 < json_size <= header - 8 <= 32 * 1024**2 or start > length:
        raise ValueError("Invalid ASAR header")
    root = json.loads(archive.read(json_size))

    def walk(node, prefix=""):
        for name, item in node["files"].items():
            if not name or name in (".", "..") or "/" in name or "\\" in name:
                raise ValueError("Invalid ASAR path")
            path = prefix + name
            if "files" in item:
                yield from walk(item, path + "/")
            elif path == "index.html" or STATIC_PATH.fullmatch(path):
                size = item["size"]
                offset = start + int(item["offset"])
                if not 0 <= size <= 64 * 1024**2 or not start <= offset <= length - size:
                    raise ValueError("Invalid ASAR file size")
                archive.seek(offset)
                data = archive.read(size)
                if len(data) != size:
                    raise ValueError("Incomplete ASAR member")
                yield path, data

    yield from walk(root)


def platform_index(source, platform, pins, version, output):
    key, name, member = ARCHIVES[platform]
    package = source / name
    files = {}
    build = None
    if package.is_symlink() or package.stat().st_size != pins[key]["bytes"]:
        raise ValueError("Unexpected package: " + name)
    with package.open("rb") as raw, tempfile.TemporaryFile() as archive:
        if digest(raw) != pins[key]["sha256"]:
            raise ValueError("Package SHA-256 mismatch: " + name)
        with zipfile.ZipFile(raw) as z:
            if z.getinfo(member).file_size > 512 * 1024**2:
                raise ValueError("Oversize archive")
            with z.open(member) as stream:
                shutil.copyfileobj(stream, archive, 1024 * 1024)
        length = archive.tell()
        archive.seek(0)
        for path, data in resources(archive, length):
            if path == "index.html":
                build = re.search(rb'<html\b[^>]*\bdata-build-id="([^"]+)"', data, re.I)[1].decode()
                continue
            key = hashlib.sha256(data).hexdigest()
            files["/" + path] = [key, len(data)]
            if output:
                dest = output / "objects" / key
                if not dest.exists():
                    dest.write_bytes(data)
    if not build or not files:
        raise ValueError("Missing Desktop web assets")
    doc = dict(version=version, platform=platform, build=build, files=files)
    content = json.dumps(doc, sort_keys=True, separators=(",", ":")).encode()
    if output:
        (output / (platform + ".json")).write_bytes(content)
    return dict(build=build, files=len(files), bytes=len(content), sha256=hashlib.sha256(content).hexdigest())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="directory containing desktop/<version>/")
    parser.add_argument("version")
    parser.add_argument("--index-only", action="store_true")
    parser.add_argument("--mac-code", type=Path, help="pinned Apple Silicon claude.app.tar.zst")
    parser.add_argument("--pins", help="release entry from desktop-releases.json, for offline deployment")
    args = parser.parse_args()
    if not re.fullmatch(r"\d+\.\d+\.\d+", args.version):
        parser.error("Invalid version")
    pins = json.loads(args.pins) if args.pins else json.loads(
        Path(__file__).with_name("desktop-releases.json").read_text(encoding="utf-8")
    )[args.version]
    base = args.root.resolve(strict=True)
    source = base / "desktop" / args.version
    parent = base / "static"
    target = parent / args.version
    if source.resolve() != source or parent.is_symlink() or target.is_symlink():
        raise ValueError("Unexpected symbolic link")
    if not args.index_only:
        parent.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=None if args.index_only else parent) as temp:
        stage = None if args.index_only else Path(temp) / "mirror"
        if stage:
            (stage / "objects").mkdir(parents=True)
        result = {p: platform_index(source, p, pins, args.version, stage) for p in ARCHIVES}
        code_hash = None
        if args.mac_code:
            code = pins["darwin-arm64"]["code"]
            with args.mac_code.open("rb") as package:
                code_hash = digest(package)
                if code_hash != code["sha256"] or package.tell() != code["bytes"]:
                    raise ValueError("Mac Code package mismatch")
                if stage:
                    package.seek(0)
                    with (stage / "objects" / code_hash).open("xb") as obj:
                        shutil.copyfileobj(package, obj)
        if stage:
            existing = target.exists()
            check = target if existing else stage
            expected = set()
            for platform, index in result.items():
                content = (check / (platform + ".json")).read_bytes()
                if hashlib.sha256(content).hexdigest() != index["sha256"]:
                    raise ValueError("Existing manifest differs")
                expected.update(record[0] for record in json.loads(content)["files"].values())
            if code_hash:
                expected.add(code_hash)
            for key in expected:
                obj = check / "objects" / key
                if obj.is_symlink() or hashlib.sha256(obj.read_bytes()).hexdigest() != key:
                    raise ValueError("Object mismatch: " + key)
            if not existing:
                stage.rename(target)
            result.update(objects=len(expected), existing=existing)
        if code_hash:
            result["macCodeSha256"] = code_hash
        print(json.dumps(result, sort_keys=True))


if __name__ == "__main__":
    main()
