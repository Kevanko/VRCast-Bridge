"""Rehearse the Windows 0.62.6 layout transition on a disposable GitHub VM.

The released EXE runs only its offline --prepare --commit path. The current
release build is read-only. An inert, separately compiled fixture carries its
exact helper records. Windows verifies a single-use in-memory signer and the
real updater MUST reject it. Only a cfg(test) harness stages it. No fixture
code runs, no trust store, shortcuts, signing files or artifacts are created.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess as sp
import sys
import tomllib

if not (os.name == "nt" and __debug__ and os.environ.get("GITHUB_ACTIONS") == "true"
        and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
        and os.environ.get("RUNNER_OS") == "Windows"
        and os.environ.get("VRCAST_OFFLINE") == "1"
        and os.environ.get("VRCAST_NO_TOOL_DOWNLOAD") == "1"):
    raise SystemExit("Only enabled for offline GitHub-hosted Windows guests")

RUST = Path(__file__).resolve().parents[1]
TEMP = Path(os.environ["RUNNER_TEMP"]).resolve(strict=True)
WORK = TEMP / "vrcast-upgrade"
ROOT = WORK / "Program Files" / "VRCast Bridge"
DATA = WORK / "AppData" / "VRCastBridge"
TOOLS = TEMP / "package" / "tools"
PUBLISHED = ROOT / "VRCast Bridge.exe"
NATIVE = RUST / "target" / "release" / "vrcast-bridge.exe"
FIXTURE = WORK / "fixture.exe"
PUBLISHER = RUST.parent / "launcher" / "assets" / "vrcast-code-signing.cer"
URL = "https://github.com/Kevanko/VRCast-Bridge/releases/download/v0.62.6/VRCast.Bridge.exe"
RELEASE_SHA = "a3da48cb074afe935a1bc16e9a08099b5d89f3fe0f7d4dc9bdfcd5e2afab123c"
# Official w64/plink.exe digest at https://the.earth.li/~sgtatham/putty/0.85/sha256sums
PLINK_SHA = "969f36879d5716aa1a9811f43a6a6510e8f08372dbeb9695b810b9c776f39c75"
PARTS = {"VRCast.AudioCapture.exe", "VRCast.WindowCapture.exe", "plink.exe"}
TEST_NAME = "update::activation::tests::upgrade_prepared_windows_layout"


def digest(path):
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def pwsh(script, **values):
    return sp.check_output(
        ["pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
         "using namespace System.Security.Cryptography\n"
         "using namespace System.Security.Cryptography.X509Certificates\n"
         "$ErrorActionPreference = 'Stop'\n" + script],
        cwd=WORK, env=dict(os.environ, **{k: str(v) for k, v in values.items()}),
        text=True, encoding="utf-8", timeout=60).strip()


def snapshot():
    files = [PUBLISHED, ROOT / "vrcast.installed"]
    for folder in (ROOT / "app" / "0.62.6", ROOT / "tools", DATA):
        files.extend(p for p in folder.rglob("*") if p.is_file())
    return {str(p.relative_to(WORK)): digest(p) for p in files}


def unpack_release():
    WORK.mkdir()
    ROOT.mkdir(parents=True)
    DATA.mkdir(parents=True)
    sp.run(["curl.exe", "--fail", "--silent", "--show-error", "--location", "--retry", "4",
            "--proto", "=https", "--proto-redir", "=https", "--max-filesize", str(512 << 20),
            "--output", str(PUBLISHED), URL], check=True, timeout=180, cwd=WORK)
    assert digest(PUBLISHED) == RELEASE_SHA, "unexpected public EXE"
    # Check the embedded publisher against the repository before --prepare.
    # The Rust harness also validates the full native WinTrust policy.
    pwsh(r"""
        $sig = Get-AuthenticodeSignature -LiteralPath $env:RELEASE_PATH
        if (!$sig.SignerCertificate -or $sig.Status -eq 'HashMismatch') {
            throw 'Missing or invalid release signature'
        }
        $hash = $sig.SignerCertificate.GetCertHashString([Security.Cryptography.HashAlgorithmName]::SHA256)
        if ($hash -ne $env:PUBLISHER_SHA) { throw 'Unexpected release publisher' }
    """, RELEASE_PATH=PUBLISHED, PUBLISHER_SHA=digest(PUBLISHER))
    (ROOT / "vrcast.installed").write_bytes(b"isolated VM")
    (DATA / "config.json").write_text(json.dumps({
        "quality": "720p", "mediaQuality": "1080p", "outputMode": "local",
        "lanAccess": False, "uiLang": "ru", "deliveryAuto": False,
    }), encoding="utf-8")
    (DATA / "install.txt").write_text(str(ROOT), encoding="utf-8")
    (DATA / "collections").mkdir()
    (DATA / "collections" / "sample.json").write_bytes(b'{"items":[],"title":"Guest"}')
    env = dict(os.environ, VRCAST_DATA_DIR=str(DATA), VRCAST_PROGRAM_DIR=str(ROOT),
               VRCAST_TOOLS_DIR=str(ROOT / "tools"), VRCAST_NO_UPDATE="1")
    sp.run([str(PUBLISHED), "--prepare", "--commit"], env=env, cwd=ROOT, timeout=90, check=True)
    assert (ROOT / "current.txt").read_text(encoding="utf-8-sig").strip() == "0.62.6"
    assert (ROOT / "app" / "0.62.6" / ".payload").is_file()
    assert (ROOT / "app" / "0.62.6" / "src" / "server.js").is_file()


def prepare():
    assert TOOLS.is_dir() and TOOLS.resolve().is_relative_to(TEMP)
    assert all((TOOLS / p).is_file() for p in PARTS if p != "plink.exe")
    unpack_release()
    plink = ROOT / "tools" / "plink.exe"
    assert 65536 < plink.stat().st_size < 32 << 20
    assert digest(plink) == PLINK_SHA, "unexpected PuTTY 0.85 helper"
    with plink.open("rb") as source, (TOOLS / plink.name).open("xb") as target:
        shutil.copyfileobj(source, target)
    assert digest(plink) == digest(TOOLS / plink.name)
    version = pwsh("(Get-Item -LiteralPath $env:PLINK_PATH).VersionInfo.FileVersion", PLINK_PATH=plink)
    print("UPGRADE release=0.62.6 sha256=matched embedded_publisher=matched",
          "prepare=ok plink_version=" + version, "plink_sha256=" + digest(plink))


def helpers(binary=NATIVE, *, extract=False):
    # Parse the actual optimized PE without loading a DLL or invoking it.
    with binary.open("rb") as pe:
        assert pe.read(2) == b"MZ"
        pe.seek(0x3c)
        pe.seek(struct.unpack("<I", pe.read(4))[0])
        assert pe.read(4) == b"PE\0\0"
        machine, count, optional = struct.unpack("<HH12xH2x", pe.read(20))
        assert machine == 0x8664 and 0 < count <= 96 and optional >= 112
        pe.seek(optional, 1)
        sections = [struct.unpack("<8sI4xII16x", pe.read(40)) for _ in range(count)]
        (_, size, raw, start), = [s for s in sections if s[0] == b".vrcast\0"]
        assert 12 < size <= raw <= 512 << 20
        pe.seek(start)
        blob = pe.read(size)
        assert len(blob) == size and blob[:8] == b"VRCGPUI1"

    n = 8

    def take(size):
        nonlocal n
        part = blob[n:n+size]
        assert len(part) == size
        n += size
        return part

    def word():
        return struct.unpack("<H", take(2))[0]

    version = take(word()).decode("ascii")
    assert version == tomllib.loads((RUST / "Cargo.toml").read_text(encoding="utf-8"))["package"]["version"]
    records = blob[n:]
    found = set()
    for _ in range(word()):
        name = take(word()).decode("ascii")
        assert name in {"tools/" + p for p in PARTS} and name not in found
        found.add(name)
        payload = take(struct.unpack("<Q", take(8))[0])
        if extract:
            assert binary == TEMP / "output" / "VRCast.Bridge.exe"
            TOOLS.mkdir(parents=True, exist_ok=True)
            with (TEMP / "package" / name).open("xb") as target:
                target.write(payload)
        assert payload.startswith(b"MZ") and payload == (TEMP / "package" / name).read_bytes()
    assert n == len(blob) and len(found) == len(PARTS)
    print("UPGRADE native_version=" + version, "helper_records_verified=" + str(len(found)))
    # Parser policy correctly excludes prerelease numbers. Use a test-only
    # stable-format number in an independent PE, keeping all records intact.
    number = b"0.63.0"
    return b"VRCGPUI1" + struct.pack("<H", len(number)) + number + records


def signed_fixture():
    (WORK / "parts.bin").write_bytes(helpers())
    (WORK / "fixture.rs").write_text("""
        #[used]
        #[unsafe(link_section = ".vrcast")]
        static PARTS: [u8; include_bytes!("parts.bin").len()] = *include_bytes!("parts.bin");
        fn main() {
            std::hint::black_box(&PARTS);
            std::process::exit(1);
        }
    """, encoding="ascii")
    sp.run(["rustc", "--edition", "2024", "-C", "debuginfo=0", "fixture.rs", "-o", "fixture.exe"],
           cwd=WORK, check=True, timeout=60)
    # No key container, PFX, personal/root certificate store, timestamp server
    # or copy of a publisher's private key. The only output is a public hash.
    issuer = pwsh(r"""
        $rsa = [RSACng]::new(2048)
        $leaf = $null
        try {
            if (!$rsa.Key.IsEphemeral) { throw 'Only an in-memory key is accepted' }
            $req = [CertificateRequest]::new('CN=VRCast isolated CI fixture', $rsa,
                [HashAlgorithmName]::SHA256, [RSASignaturePadding]::Pkcs1)
            $eku = [OidCollection]::new()
            [void]$eku.Add([Oid]::new('1.3.6.1.5.5.7.3.3'))
            $req.CertificateExtensions.Add([X509EnhancedKeyUsageExtension]::new($eku,$true))
            $req.CertificateExtensions.Add([X509KeyUsageExtension]::new(
                [X509KeyUsageFlags]::DigitalSignature,$true))
            $now = [DateTimeOffset]::UtcNow
            $leaf = $req.CreateSelfSigned($now.AddMinutes(-5), $now.AddHours(1))
            $null = Set-AuthenticodeSignature -FilePath $env:FIXTURE_PATH -Certificate $leaf -IncludeChain Signer -HashAlgorithm SHA256
            $sig = Get-AuthenticodeSignature -LiteralPath $env:FIXTURE_PATH
            $sha = $leaf.GetCertHashString([HashAlgorithmName]::SHA256)
            if (!$sig.SignerCertificate -or $sig.Status -eq 'HashMismatch' -or
                $sig.SignerCertificate.GetCertHashString([HashAlgorithmName]::SHA256) -ne $sha) {
                throw 'Fixture did not get its one-time signature'
            }
            $sha.ToLowerInvariant()
        } finally {
            if ($null -ne $leaf) { $leaf.Dispose() }
            $rsa.Dispose()
        }
    """, FIXTURE_PATH=FIXTURE)
    assert re.fullmatch("[0-9a-f]{64}", issuer) and issuer != digest(PUBLISHER)
    return issuer


def test():
    assert WORK.resolve(strict=True).is_relative_to(TEMP)
    assert Path(os.environ["VRCAST_BUNDLE"]).resolve(strict=True) == TOOLS.parent
    assert digest(PUBLISHED) == RELEASE_SHA
    assert digest(TOOLS / "plink.exe") == digest(ROOT / "tools" / "plink.exe") == PLINK_SHA
    before = snapshot()
    native_sha = digest(NATIVE)
    issuer = signed_fixture()
    env = dict(os.environ, VRCAST_FIXTURE_ISSUER=issuer, VRCAST_FIXTURE_SHA256=digest(FIXTURE))
    output = sp.run(["cargo", "test", "--offline", "--release", "--locked", "--lib", TEST_NAME,
                     "--", "--exact", "--ignored", "--nocapture"],
                    cwd=RUST, env=env, stdout=sp.PIPE, text=True, encoding="utf-8", timeout=600)
    print(output.stdout, end="")
    output.check_returncode()
    assert "synthetic_commit=ok" in output.stdout and "1 passed;" in output.stdout
    assert snapshot() == before and digest(NATIVE) == native_sha
    assert (ROOT / "current.txt").read_text(encoding="utf-8-sig").strip() == "0.63.0"
    stage = ROOT / "app" / "0.63.0"
    marker = json.loads((stage / ".payload").read_text(encoding="utf-8"))
    assert marker["sha256"] == digest(FIXTURE) == digest(stage / PUBLISHED.name)
    files = {path.relative_to(stage).as_posix() for path in stage.rglob("*") if path.is_file()}
    assert files == {PUBLISHED.name, ".payload"} | {"tools/" + name for name in PARTS}
    print("UPGRADE release_tree_unchanged=true profile_unchanged=true native_unchanged=true",
          "fixture_executed=false real_update_executed=false")


if __name__ == "__main__":
    if sys.argv[1:] == ["prepare"]:
        prepare()
    elif sys.argv[1:] == ["capture-reference"]:
        unpack_release()
        capture=ROOT / "tools" / "VRCast.WindowCapture.exe"
        assert capture.is_file() and capture.resolve().is_relative_to(WORK)
        print("WGC_REFERENCE release=0.62.6 sha256=matched embedded_publisher=matched helper_sha256="+digest(capture))
    elif sys.argv[1:] == ["test"]:
        test()
    else:
        raise SystemExit("usage: upgrade.py [prepare|test|capture-reference]")
