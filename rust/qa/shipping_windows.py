"""Hosted-only acceptance of the actual signed Windows release asset.

The legacy launcher, WebView, download, publisher pin, swap, bootstrap and
shortcuts are unmodified. Only the pre-publication Releases response and
asset host are local to the disposable VM. Never put keys in this job.
"""
from contextlib import contextmanager, suppress
import ctypes as c
from ctypes import wintypes as w
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
from threading import Thread
import time
import tomllib
from urllib.request import Request, urlopen
import wave

from upgrade import (PUBLISHER, PARTS, PLINK_SHA, RELEASE_SHA, RUST, TEMP, TOOLS, WORK,
                     digest, helpers, pwsh)

EXE = TEMP / "output" / "VRCast.Bridge.exe"
PREVIOUS = {"0.62.6": RELEASE_SHA,
            "0.61.6": "c3149c88ebd6f512cd74ff2fa9365de11a1518e81620fa5b18224e6a08987a85"}
NUMBER = tomllib.loads((RUST / "Cargo.toml").read_text("utf-8"))["package"]["version"]
NOTES = (RUST.parent / "docs" / "releases" / f"{NUMBER}.md").read_text("utf-8")


def published_asset():
    assert __debug__ and os.environ["GITHUB_REF"]=="refs/heads/main"
    assert os.environ["GITHUB_REPOSITORY"]=="Kevanko/VRCast-Bridge"
    assert os.environ["GITHUB_EVENT_NAME"]=="workflow_dispatch" and "VRCAST_UPDATE_API" not in os.environ
    repo="Kevanko/VRCast-Bridge"
    with urlopen(Request(f"https://api.github.com/repos/{repo}/releases/latest",
                         headers={"User-Agent":"VRCast-Bridge-release-verifier"}),timeout=30) as reply:
        release=json.load(reply)
    assert release["tag_name"]=="v"+NUMBER and not release["draft"] and not release["prerelease"]
    assert release["body"].replace("\r\n","\n").strip()==NOTES.strip()
    files={a["name"]:a for a in release["assets"]}
    assert len(release["assets"])==3 and set(files)=={
        EXE.name,f"VRCast-Bridge-{NUMBER}-amd64.deb",f"VRCast-Bridge-{NUMBER}-x86_64.AppImage"}
    asset=files[EXE.name]
    url=f"https://github.com/{repo}/releases/download/v{NUMBER}/{EXE.name}"
    assert asset["browser_download_url"]==url and asset["digest"]=="sha256:"+os.environ["PUBLIC_SHA256"]
    assert 1024<asset["size"]<512<<20
    EXE.parent.mkdir()
    sp.run(["curl.exe","--fail","--silent","--show-error","--location","--retry","4",
            "--proto","=https","--proto-redir","=https","--max-filesize",str(asset["size"]),
            "-o",str(EXE),url],check=True,timeout=240)
    assert EXE.stat().st_size==asset["size"] and digest(EXE)==os.environ["PUBLIC_SHA256"]
    print("SHIP_PUBLIC",NUMBER,"api=true digest=true notes=true assets=3",flush=True)


if __name__=="__main__" and sys.argv[1:]==["public"]:
    published_asset()
SIZE = EXE.stat().st_size
SHA = digest(EXE)
LAUNCHER = "VRCast Bridge.exe"
assert os.getenv("GITHUB_REPOSITORY") == "Kevanko/VRCast-Bridge"
assert os.getenv("VRCAST_NO_PREFETCH") == os.getenv("VRCAST_NO_OPEN") == "1"
assert not os.getenv("SIGN_PFX") and not os.getenv("SIGN_PFX_PASSWORD")
assert EXE.resolve(strict=True).is_relative_to(TEMP) and 1024 < SIZE < 512 << 20


def check_publisher(exe, version=""):
    pwsh(r"""
        $sig = Get-AuthenticodeSignature -LiteralPath $env:RELEASE_PATH
        if (!$sig.SignerCertificate -or $sig.Status -notin @('Valid','UnknownError','NotTrusted')) {
            throw 'Missing or invalid production signature'
        }
        if ($sig.SignerCertificate.GetCertHashString([HashAlgorithmName]::SHA256) -ne $env:PUBLISHER_SHA) {
            throw 'Unexpected release publisher'
        }
        if ($env:VERIFY_NUMBER) {
            $info = (Get-Item -LiteralPath $env:RELEASE_PATH).VersionInfo
            if ($info.FileVersion -ne $env:VERIFY_NUMBER -or $info.ProductVersion -ne $env:VERIFY_NUMBER -or
                $info.OriginalFilename -ne 'VRCast Bridge.exe') { throw 'Incorrect release resource' }
        }
    """, RELEASE_PATH=exe, PUBLISHER_SHA=digest(PUBLISHER), VERIFY_NUMBER=version)


@contextmanager
def publication():
    class Origin(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path == "/latest":
                self.server.checks += 1
                url = f"http://127.0.0.1:{self.server.server_port}/VRCast.Bridge.exe"
                body = json.dumps(dict(tag_name="v"+NUMBER, body=NOTES, draft=False, prerelease=False,
                    assets=[dict(name=EXE.name, browser_download_url=url, size=SIZE, digest="sha256:"+SHA)])).encode()
                self.send_response(200)
                self.send_header("Content-Type","application/json")
                self.send_header("Content-Length",str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif self.path == "/VRCast.Bridge.exe":
                self.server.downloads += 1
                self.send_response(200)
                self.send_header("Content-Length",str(SIZE))
                self.send_header("Content-Type","application/octet-stream")
                self.end_headers()
                with EXE.open("rb") as source:
                    while block := source.read(256 * 1024):
                        self.wfile.write(block)
                        time.sleep(.025)
            else:
                self.send_error(404)

    with ThreadingHTTPServer(("127.0.0.1",0), Origin) as server:
        server.checks = server.downloads = 0
        worker=Thread(target=server.serve_forever)
        worker.start()
        try:
            yield server
        finally:
            server.shutdown()
            worker.join()


def shortcuts(target=None):
    raw = pwsh(r"""
        $ws = New-Object -ComObject WScript.Shell
        $shell = New-Object -ComObject Shell.Application
        $list = @()
        foreach ($kind in @('DesktopDirectory','Programs')) {
            $directory = [Environment]::GetFolderPath($kind)
            $file = Join-Path $directory 'VRCast Bridge.lnk'
            if (Test-Path -LiteralPath $file) {
                $item = $shell.NameSpace($directory).ParseName('VRCast Bridge.lnk')
                if (!$item.IsLink) { throw 'Not a shell link' }
                $link = $item.GetLink
                if (!$link.Path -or $link.Arguments) { throw 'Missing shortcut target or unexpected arguments' }
                $list += @{file=$file; path=$link.Path; cwd=$link.WorkingDirectory;
                           wsh=$ws.CreateShortcut($file).TargetPath}
            }
        }
        ConvertTo-Json -InputObject $list -Compress
    """)
    files=[]
    for link in json.loads(raw):
        assert target is not None, "unclean desktop or Start menu"
        # WScript.Shell can return a DOS alias in a non-ANSI directory.
        # Verify the Unicode target and working directory used by Explorer.
        dest, cwd=Path(link["path"]),Path(link["cwd"])
        print("SHIP_SHORTCUT","wsh_exact",Path(link["wsh"])==target,
              "unicode_exact",dest==target,"working_dir",cwd==target.parent,flush=True)
        assert dest.is_absolute() and dest.resolve(strict=True)==target.resolve(strict=True),link
        assert cwd.is_absolute() and cwd.resolve(strict=True)==target.parent.resolve(strict=True),link
        files.append(Path(link["file"]))
    assert len(files)==(0 if target is None else 2) and len(files)==len(set(files))
    return files


def legacy_ui(number, folder, origin):
    from first_launch import (MAIN, NET, Session, UI, click_control, free_port, geometry, install,
                              psutil, request, stable_controls, wait, within, check_native_settings)

    source=folder/(number+".exe")
    url="https://github.com/Kevanko/VRCast-Bridge/releases/download/v"+number+"/VRCast.Bridge.exe"
    sp.run(["curl.exe","--fail","--silent","--show-error","--location","--retry","4",
            "--proto","=https","--proto-redir","=https","--max-filesize",str(512<<20),
            "-o",str(source),url],check=True,timeout=240)
    assert digest(source)==PREVIOUS[number]
    check_publisher(source)
    shortcuts()
    # 0.61.6 has no directory override. Use a separate, clean Windows VM
    # per version, with the original user-profile and shortcut locations.
    data=Path(os.environ["LOCALAPPDATA"])/"VRCastBridge"
    assert not data.exists() and not (data.parent/"Programs"/MAIN).exists()
    port=free_port()
    env=dict(os.environ, VRCAST_OFFLINE="0", VRCAST_NO_UPDATE="1",
             VRCAST_PORT=str(port), VRCAST_RTSP_PORT=str(port+1))
    if origin is None:
        assert "VRCAST_UPDATE_API" not in env
        env.pop("VRCAST_NO_UPDATE",None)
    else:
        env["VRCAST_UPDATE_API"]=f"http://127.0.0.1:{origin.server_port}/latest"
        if number=="0.62.6":
            # Only the legacy JS updater uses the simulated listing. The
            # installed native build always contacts the actual GitHub API.
            env.pop("VRCAST_NO_UPDATE",None)
    for key in ("VRCAST_DATA_DIR","VRCAST_TOOLS_DIR","VRCAST_PROGRAM_DIR"):
        env.pop(key,None)
    # Python uppercases Windows environment keys. Node sorts and deduplicates
    # them when spawning PowerShell, so a second PSMODULEPATH shadows the old
    # launcher's own PSModulePath override. Preserve the runner's value but
    # pass the same spelling that a normal Windows desktop inherits.
    if "PSMODULEPATH" in env:
        env["PSModulePath"]=env.pop("PSMODULEPATH")
    # 0.61.6 creates its own shortcuts with ANSI WScript.Shell. The next
    # launcher uses IShellLinkW, so cover a Unicode destination in 0.62.6.
    directory="Install 1" if number=="0.61.6" else "Установка № 1"
    if number=="0.62.6":
        import windows_perf as perf
        perf.prepare_media()
        env["PATH"]=str(perf.ROOT)+os.pathsep+env["PATH"]

    class Installed(Session):
        def __init__(self):
            self.data=data
            self.port=port
            self.path=folder
            self.program=folder/directory/MAIN
            self.installed=self.program/LAUNCHER
            self.payload=self.program/"app"/NUMBER/LAUNCHER
            self.observed=[]
            self.launched=sp.Popen([source], env=env, cwd=folder)
            self.processes={self.launched.pid:psutil.Process(self.launched.pid)}

        def track(self):
            super().track()
            for proc in psutil.process_iter(("exe",)):
                if proc.info["exe"] and Path(proc.info["exe"])==self.payload:
                    self.processes[proc.pid]=proc

        def owner(self, hwnd):
            pid=w.DWORD()
            UI.GetWindowThreadProcessId(hwnd,c.byref(pid))
            return self.processes[pid.value]

        def window(self, exe):
            hwnd=self.find(MAIN)
            if hwnd:
                with suppress(psutil.Error,KeyError):
                    if Path(self.owner(hwnd).exe())==exe:
                        return hwnd

    def post(path, obj):
        base=f"http://127.0.0.1:{port}"
        req=Request(base+path,data=json.dumps(obj).encode(),
                    headers={"Origin":base,"Content-Type":"application/json"})
        with NET.open(req,timeout=20) as res:
            return json.load(res)

    def state():
        try:
            return json.loads(request(port,"/api/status?logs=0") or "{}")
        except ValueError:
            return {}

    def transition(app, retry):
        hwnd=wait("installed legacy WebView",lambda:app.window(app.installed),90)
        wait("legacy app version",lambda:state().get("appVersion")==number,50)
        # No manual call to update/check. Let the release timer prompt.
        current=wait("automatic release check",lambda:(
            item if (item:=state().get("update",{})).get("available") else None),45)
        assert current["version"]==NUMBER and not current.get("installing")
        if origin is not None:
            assert origin.checks>=1 and origin.downloads==retry
        assert current.get("notes","").strip().replace("\r\n","\n")==NOTES[:400].strip()
        def offered():
            code,rects=stable_controls(hwnd)
            if code==0 and {"updateDialog","updateNow","updateLater"}.issubset(rects):
                return rects
        controls=wait("legacy update buttons",offered)
        client=geometry(hwnd)["client"]
        dialog=controls["updateDialog"]
        assert within(dialog,client) and dialog[2]<=round(481*geometry(hwnd)["dpi"]/96)
        for key in ("updateNow","updateLater","updateSkip","updateVersion","updateNotes"):
            if key in controls:
                assert within(controls[key],dialog), (key,controls[key],dialog)
        if origin is not None:
            assert origin.downloads==retry
        print("SHIP_OFFER",number,"to",NUMBER,"dialog",dialog,"now",controls["updateNow"],
              "before_click_downloads",origin.downloads-retry if origin else "public","notes=matched",flush=True)
        old=app.owner(hwnd)
        UI.SetForegroundWindow(hwnd)
        wait("offer foreground",lambda:UI.GetForegroundWindow()==hwnd.value)
        click_control(hwnd,controls["updateNow"])
        samples=[]
        start=time.monotonic()
        while old.is_running() and time.monotonic()-start<100:
            item=state().get("update",{})
            if item.get("error"):
                explain_legacy_check(data,folder,env)
                raise AssertionError("legacy apply error: "+str(item["error"]).split("http")[0][:170])
            if item.get("installing"):
                samples.append(int(item.get("percent",0)))
            time.sleep(.1)
        if origin is not None:
            assert origin.downloads==retry+1
        assert not old.is_running()
        assert any(0<p<100 for p in samples) and samples==sorted(samples),samples[:20]
        print("SHIP_DOWNLOAD",number,"samples",len(samples),"peak",max(samples),"legacy_exited=true",flush=True)

    app=Installed()

    def installed_connectors():
        # A failed trial is force-closed before its controller can run Drop.
        # Check the exact installed binary, even after its parent disappeared.
        # Never print command lines (a server attachment may carry credentials).
        result=[]
        for proc in psutil.process_iter(("name",)):
            if (proc.info["name"] or "").lower()!="plink.exe":
                continue
            with suppress(psutil.NoSuchProcess):
                if Path(proc.exe())!=app.payload.parent/"tools"/"plink.exe":
                    continue
                args=proc.cmdline()
                kind="forward" if "-R" in args else "probe" if args[-1:]==["exit"] else "other"
                result.append((proc.pid,proc.ppid(),kind))
        return result

    def check_closed(phase):
        remaining=installed_connectors()
        if remaining:
            print("SHIP_CHILDREN",number,phase,"pending",remaining,flush=True)
            wait("installed connector exit after "+phase,lambda:not installed_connectors(),2)
        print("SHIP_CHILDREN",number,phase,"remaining=0",flush=True)

    try:
        install(app,shortcuts=True)
        wait("legacy launch",lambda:app.window(app.installed),100)
        wait("legacy status",lambda:state().get("appVersion")==number,60)
        links=shortcuts(app.installed)
        assert digest(app.installed)==PREVIOUS[number] and (app.program/"vrcast.installed").is_file()
        # Seed the on-disk queue and preferences through the original service.
        # Only synthetic local inputs. Use an actual video as the first entry
        # on the currently published version to exercise the shipped player.
        media=[]
        for index in (1,2):
            if number=="0.62.6" and index==1:
                path=folder/"Ролик 1.mp4"
                shutil.copyfile(perf.ROOT/"sample.mp4",path)
                media.append(str(path))
                continue
            path=folder/f"Ролик {index}.wav"
            with wave.open(str(path),"wb") as file:
                file.setparams((1,2,8000,0,"NONE","not compressed"))
                file.writeframes(bytes(32000))
            media.append(str(path))
        post("/api/config",dict(videoBitrate=2500,uiLang="ru",outputMode="local",deliveryAuto=False,
                                theme="midnight",fps=30,mediaFps=30,encoderMode="cpu",
                                closeToTray=False,lanAccess=False,quality="720p",mediaQuality="720p"))
        post("/api/queue/local",dict(paths=media))
        saved=state()
        assert [x["sourceUrl"] for x in saved["queue"]]==media
        assert saved["config"]["videoBitrate"]==2500 and saved["config"]["closeToTray"] is False
        key=[x["id"] for x in saved["queue"]]
        print("SHIP_LEGACY",number,"queue=2 shortcuts=2 settings=true",flush=True)
        old_dir=app.program/"app"/number
        old_hash=digest(old_dir/"src/server.js") if number=="0.62.6" else None
        current=app.program/"current.txt"
        target=app.payload.parent
        attempts=0
        if origin is not None:
            # First refuse an unmanaged destination, before running a payload.
            target.mkdir(parents=True)
            sentinel=target/"unrelated.txt"
            sentinel.write_bytes(b"untouched")
            transition(app,attempts)
            attempts+=1
            wait("automatic rollback to legacy service",lambda:state().get("appVersion")==number,95)
            assert digest(app.installed)==PREVIOUS[number] and sentinel.read_bytes()==b"untouched"
            assert [x["id"] for x in state()["queue"]]==key
            assert shortcuts(app.installed)==links
            if number=="0.62.6":
                assert current.read_text("utf-8-sig").strip()==number
            assert target.resolve().is_relative_to(folder) and list(target.iterdir())==[sentinel]
            sentinel.unlink()
            target.rmdir()
            print("SHIP_ROLLBACK",number,"launcher=true queue=true shortcuts=true foreign_preserved=true",flush=True)
            if number=="0.61.6":
                # The pre-collections version has no current.txt. Lock an
                # authentic legacy marker to fail only the final atomic swap
                # after the actual GPUI child has already migrated the queue.
                assert not current.exists() and not (data/"collections").exists()
                with current.open("xb") as marker:
                    marker.write(number.encode())
                with current.open("rb"):
                    transition(app,attempts)
                    attempts+=1
                    during=set()
                    def rolled_back():
                        during.update(installed_connectors())
                        return state().get("appVersion")==number
                    wait("rollback after profile migration",rolled_back,100)
                print("SHIP_TRIAL",number,"precommit_connectors",sorted(during),flush=True)
                check_closed("rollback")
                assert not during, "unconfirmed trial started a public connector"
                assert digest(app.installed)==PREVIOUS[number]
                assert current.read_text()==number and (data/"queue.json.migrated").is_file()
                assert [x["id"] for x in state()["queue"]]==key
                current.unlink()
                added=folder/"Ролик 3.wav"
                shutil.copyfile(media[0],added)
                post("/api/queue/local",dict(paths=[str(added)]))
                media.append(str(added))
                rows=state()["queue"]
                assert [x["sourceUrl"] for x in rows]==media
                key=[x["id"] for x in rows]
                print("SHIP_ROLLBACK",number,"late_failure=true edited_after_rollback=3",flush=True)
        transition(app,attempts)
        hwnd=wait("new production GPUI window",lambda:app.window(app.payload),90)
        wait("service and version commit",lambda:request(port,"/stream/ping")==b"vrcast"
             and current.is_file() and current.read_text("utf-8-sig").strip()==NUMBER,55)
        assert digest(app.installed)==digest(app.payload)==SHA
        if old_hash:
            assert digest(old_dir/"src/server.js")==old_hash
        for helper in PARTS:
            assert digest(target/"tools"/helper)==digest(TOOLS/helper)
        assert shortcuts(app.installed)==links

        def persisted():
            cfg=json.loads((data/"config.json").read_text("utf-8-sig"))
            assert cfg["videoBitrate"]==2500 and cfg["closeToTray"] is False
            collections=data/"collections"
            active=json.loads((collections/"index.json").read_text("utf-8-sig"))["active"]
            rows=json.loads((collections/(active+".json")).read_text("utf-8-sig"))["items"]
            assert [x["sourceUrl"] for x in rows]==media and [x["id"] for x in rows]==key, (len(rows),len(media))
            assert Path((data/"install.txt").read_text("utf-8-sig").strip())==app.program
            assert not list((app.program/"app").glob(".native-trial-*"))

        def close(hwnd):
            process=app.owner(hwnd)
            assert UI.PostMessageW(hwnd,0x10,0,0)
            assert process.wait(timeout=20)==0
            wait("local service shut down",lambda:not request(port,"/stream/ping"))
            check_closed("window")

        persisted()
        UI.SetForegroundWindow(hwnd)
        check_native_settings(hwnd)
        assert app.window(app.payload).value==hwnd.value
        print("SHIP_UPGRADE",number,"to",NUMBER,"same_sha=true helpers=3 settings=true queue",len(key),flush=True)
        if number=="0.62.6":
            log=data/"logs"/"vrcast-debug.log"
            def checked_by_native():
                if not log.is_file():
                    return False
                lines=log.read_text("utf-8-sig",errors="replace").splitlines()
                events=[name for line in lines for name in
                        ("UPD_NO_NEWER","UPD_AVAILABLE","UPD_CHECK_FAILED") if f" {name} " in line]
                if not events:
                    return False
                assert events[-1]=="UPD_NO_NEWER", events[-1]
                return True
            wait("automatic check from installed native desktop",checked_by_native,55)
            assert app.window(app.payload).value==hwnd.value
            print("SHIP_NATIVE_CHECK actual_api=true no_newer=true same_window=true",flush=True)
            # Use only the GUI and the public loopback viewer. No QA hooks,
            # mocked status, synthetic launcher or private control API.
            proc=app.owner(hwnd)
            url=f"http://127.0.0.1:{port}/stream/"
            wait("enabled broadcast button",lambda:perf.button(hwnd)>=30)
            perf.click_button(hwnd,proc.pid)
            wait("broadcast starts",lambda:perf.button(hwnd)<30)
            time.sleep(6)
            tag="gpui-shipped"
            perf.stream_profile(url,tag,proc)
            started=time.monotonic()
            with perf.capture_viewer(url) as capture:
                time.sleep(24)
            wall=time.monotonic()-started
            assert perf.button(hwnd)<30 and app.window(app.payload).value==hwnd.value
            perf.click_button(hwnd,proc.pid)
            wait("broadcast stops",lambda:perf.button(hwnd)>=30)
            report=perf.decoded_delivery(tag,capture,perf.reference_colors(),wall)
            assert not report["request_errors"],report
            print("SHIP_PLAYBACK",number,"window=true start=true decode=true stop=true",flush=True)
            persisted()
        close(hwnd)
        for link in links:
            sp.run([sys.executable,"-c","import os,sys; os.startfile(sys.argv[1])",str(link)],
                   check=True,env=env,timeout=25)
            hwnd=wait("reopen payload via shortcut",lambda:app.window(app.payload),50)
            wait("service via shortcut",lambda:request(port,"/stream/ping")==b"vrcast")
            persisted()
            close(hwnd)
        print("SHIP_LINKS",number,"desktop=true start_menu=true clean_exit=true queue",len(key),flush=True)
    finally:
        app.close()


def explain_legacy_check(data, folder, env):
    # Only the legacy verifier diagnostics in this disposable profile.
    for path in (data/"logs/vrcast-debug.log",data/"vrcast-debug.log"):
        if path.is_file():
            lines=[line for line in path.read_text("utf-8",errors="replace").splitlines()
                   if "Проверка подписи (попытка" in line]
            for line in lines[-2:]:
                print("SHIP_VERIFIER",line.split("Проверка подписи",1)[1][:250],flush=True)
    temporary=folder/"signature.exe.part"
    shutil.copyfile(EXE,temporary)
    assert digest(temporary)==SHA
    for explicit in (False,True):
        trial=dict(env,VRCAST_VERIFY_PATH=str(temporary))
        if explicit:
            trial["PSMODULEPATH"]=str(Path(trial["SYSTEMROOT"])/"System32/WindowsPowerShell/v1.0/Modules")
        command="(Get-AuthenticodeSignature -LiteralPath $env:VRCAST_VERIFY_PATH) | " \
                "ForEach-Object { $_.Status.ToString() + [char]124 + [bool]$_.SignerCertificate }"
        result=sp.run(["powershell.exe","-NoProfile","-NonInteractive","-Command",command],
                      env=trial,capture_output=True,timeout=30)
        print("SHIP_VERIFIER","system_modules",explicit,"status",result.returncode,
              "output",result.stdout[:60],"error",result.stderr[:160],flush=True)


@contextmanager
def shipping_directory():
    temporary=tempfile.TemporaryDirectory(dir=TEMP,prefix="shipping-")
    folder=Path(temporary.name).resolve()
    assert folder.parent==TEMP and not folder.is_relative_to(RUST.parent)
    try:
        yield folder
    finally:
        # A Windows handle can outlast the successful application shutdown.
        # Retry only the observed sharing/access error on this guest's Plink.
        deadline=time.monotonic()+8
        retried=False
        while True:
            try:
                temporary.cleanup()
            except PermissionError as error:
                if error.winerror not in (5,32,33) or not error.filename:
                    raise
                blocked=Path(error.filename).resolve()
                if (not blocked.is_relative_to(folder)
                        or blocked.parts[-4:]!=("app",NUMBER,"tools","plink.exe")
                        or time.monotonic()>=deadline):
                    raise
                if not retried:
                    import psutil

                    owners=[p.pid for p in psutil.process_iter(("exe",))
                            if p.info["exe"] and Path(p.info["exe"])==blocked]
                    print("SHIP_CLEANUP plink retry winerror",error.winerror,
                          "matching_executable_pids",owners,flush=True)
                    retried=True
                time.sleep(.25)
            else:
                if retried:
                    print("SHIP_CLEANUP plink released",flush=True)
                break


def main():
    (mode,)=sys.argv[1:]
    assert mode in ("verify","fresh","public",*PREVIOUS)
    WORK.mkdir(exist_ok=True)
    check_publisher(EXE,NUMBER)
    helpers(EXE,extract=mode!="verify")
    assert digest(TOOLS/"plink.exe")==PLINK_SHA
    for name in sorted(PARTS-{"plink.exe"}):
        check_publisher(TOOLS/name)
    print("SHIP_VERIFIED",NUMBER,"installer_and_helpers_pinned=true","bytes",SIZE,"sha256",SHA,flush=True)
    if mode=="verify":
        return
    assert os.getenv("VRCAST_SETUP_GUEST")=="github-hosted"
    with shipping_directory() as folder:
        if mode=="fresh":
            from install_trial import exercise
            exercise(folder,EXE)
        elif mode=="public":
            assert os.getenv("GITHUB_REF")=="refs/heads/main"
            assert os.environ["PUBLIC_SHA256"]==SHA
            legacy_ui("0.62.6",folder,None)
        else:
            with publication() as origin:
                legacy_ui(mode,folder,origin)
    assert digest(EXE)==SHA


if __name__=="__main__":
    main()
