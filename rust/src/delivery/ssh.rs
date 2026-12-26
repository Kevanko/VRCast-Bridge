//! User-initiated relay setup and the optional anonymous SSH tunnel providers.
//! Never forward the user's SSH agent, password or default identities to them.
use super::{Options, network::valid_host, number, process, servers, string};
use anyhow::{Result, anyhow, bail, ensure};
use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::timeout;

const INSTALL: &str = include_str!("../../../server/install.sh");

// Only remove files installed by this specific relay. Leave unrelated user
// files, user accounts, existing folder contents and other services alone.
const REMOVE: &str = r#"
set -eu
dir=/opt/vrcast-relay
unit=/etc/systemd/system/vrcast-relay.service
test ! -L "$dir" && test -d "$dir" || exit 1
test ! -L "$unit" && grep -Fxq "ExecStart=$dir/mediamtx $dir/mediamtx.yml" "$unit" || exit 1
test "$(cat "$dir/port")" = "$VRCAST_PORT" || exit 1
systemctl disable --now vrcast-relay
rm -f -- "$unit"
systemctl daemon-reload
if command -v ufw >/dev/null 2>&1 && ufw status 2>/dev/null | grep -q 'Status: active'; then
  ufw delete allow "$VRCAST_PORT/tcp" >/dev/null 2>&1 || true
  ufw delete allow "$(( VRCAST_PORT + 10 ))/tcp" >/dev/null 2>&1 || true
fi
if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  firewall-cmd --permanent --remove-port="$VRCAST_PORT/tcp" >/dev/null 2>&1 || true
  firewall-cmd --permanent --remove-port="$(( VRCAST_PORT + 10 ))/tcp" >/dev/null 2>&1 || true
  firewall-cmd --reload >/dev/null 2>&1 || true
fi
rm -f -- "$dir/mediamtx" "$dir/mediamtx.yml" "$dir/publish.key" "$dir/port"
rmdir "$dir" 2>/dev/null || true
if grep -Fxq 'DIR=/opt/vrcast-relay' /usr/local/bin/vrcast 2>/dev/null; then
  rm -f -- /usr/local/bin/vrcast
fi
echo 'VRCAST_OK removed'
"#;

fn valid_fingerprint(key: &str) -> bool {
    key.strip_prefix("SHA256:").is_some_and(|s| (43..=44).contains(&s.len())
        && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=')))
}

fn validate(host: &str, user: &str) -> Result<()> {
    ensure!(valid_host(host), "Неверный адрес SSH");
    ensure!(!user.is_empty() && user.len() <= 64 && !user.starts_with('-')
        && user.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.')),
        "Неверное имя пользователя SSH");
    Ok(())
}

async fn fingerprint(plink: &Path, host: &str, port: u16, user: &str) -> Result<String> {
    validate(host, user)?;
    let mut child = process(plink)
        .args(["-ssh", "-batch", "-noagent", "-T", "-P", &port.to_string(), "-l", user, host, "exit"])
        .spawn()?;
    let stdout = child.stdout.take().ok_or_else(|| anyhow!("Нет ответа SSH."))?;
    let stderr = child.stderr.take().ok_or_else(|| anyhow!("Нет ответа SSH."))?;
    let (err, out, _) = timeout(Duration::from_secs(20), async {
        tokio::try_join!(probe_output(stderr), probe_output(stdout), child.wait())
    }).await.map_err(|_| anyhow!("Сервер не отвечает по SSH."))??;
    for data in [err, out] {
        let log = String::from_utf8_lossy(&data);
        for entry in log.split_ascii_whitespace() {
            if valid_fingerprint(entry) { return Ok(entry.to_owned()); }
        }
    }
    bail!("Не удалось получить отпечаток ключа SSH.");
}

async fn probe_output(stream: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![];
    stream.take(65_537).read_to_end(&mut bytes).await?;
    if bytes.len() > 65_536 { return Err(std::io::ErrorKind::InvalidData.into()); }
    Ok(bytes)
}

pub(super) async fn tunnel_command(opts: &Options, service: &str, target: &str, port: u16, pinggy: bool) -> Result<Command> {
    let user = if pinggy { "free" } else { "nokey" };
    validate(target, user)?;
    let forward = format!("80:127.0.0.1:{}", opts.port);
    if let Some(plink) = &opts.tools.plink {
        let key = fingerprint(plink, target, port, user).await?;
        let mut cmd = process(plink);
        cmd.args(["-ssh", "-batch", "-noagent", "-T", "-no-antispoof", "-hostkey", &key]);
        if pinggy { cmd.args(["-pw", ""]); }
        cmd.args(["-P", &port.to_string(), "-R", &forward, "-l", user, target]);
        return Ok(cmd);
    }
    let exe = opts.tools.ssh.as_deref().ok_or_else(|| anyhow!("SSH не найден"))?;
    let mut cmd = process(exe);
    let known = opts.data_dir.join("tunnel_known_hosts");
    let known = known.to_string_lossy().replace('%', "%%").replace('\\', "/");
    ensure!(!known.contains(['"', '\r', '\n']), "Недопустимый путь к списку ключей SSH.");
    cmd.args(["-F", "none", "-o", "StrictHostKeyChecking=accept-new", "-o", "ForwardAgent=no",
        "-o", "IdentityAgent=none", "-o", "PubkeyAuthentication=no", "-o", "KbdInteractiveAuthentication=no",
        "-o", "GSSAPIAuthentication=no", "-o", "HostbasedAuthentication=no",
        "-o", &format!("UserKnownHostsFile=\"{known}\""), "-o", &format!("HostKeyAlias={service}"),
        "-o", if pinggy { "PasswordAuthentication=yes" } else { "PasswordAuthentication=no" },
        "-o", "NumberOfPasswordPrompts=1", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=2",
        "-o", "ExitOnForwardFailure=yes", "-o", "ConnectTimeout=15", "-T", "-p", &port.to_string(),
        "-R", &forward, "-l", user, target]);
    if pinggy {
        #[cfg(unix)]
        cmd.env("SSH_ASKPASS", "/bin/true").env("SSH_ASKPASS_REQUIRE", "force");
        #[cfg(windows)]
        bail!("Для Pinggy нужен компонент PuTTY.");
    }
    cmd.env_remove("SSH_AUTH_SOCK");
    Ok(cmd)
}

async fn collect(mut child: Child) -> Result<String> {
    let mut stdout = child.stdout.take().ok_or_else(|| anyhow!("Нет ответа SSH"))?.take(1024 * 1024);
    let mut bytes = vec![];
    let (_, exit) = tokio::try_join!(stdout.read_to_end(&mut bytes), child.wait())?;
    ensure!(exit.success() && bytes.len() < 1024 * 1024,
        "Не удалось выполнить операцию. Проверьте пароль, отпечаток ключа и права пользователя SSH.");
    let reply = String::from_utf8_lossy(&bytes);
    let line = reply.lines().find(|line| line.starts_with("VRCAST_OK "))
        .ok_or_else(|| anyhow!("Сервер не подтвердил операцию."))?;
    Ok(line.to_owned())
}

#[cfg(windows)]
async fn authenticated(mut cmd: Command, host: &str, password: &str, script: &str) -> Result<String> {
    use std::os::windows::io::AsRawHandle;
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

    let name = format!(r"\\.\pipe\vrcast-{}", uuid::Uuid::new_v4().simple());
    let mut pipe = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name)?;
    let mut child = cmd.args(["-pwfile", &name, host, "bash -s"]).spawn()?;
    let id = child.id().ok_or_else(|| anyhow!("Не удалось запустить SSH."))?;
    tokio::select! {
        result = pipe.connect() => result?,
        _ = child.wait() => bail!("Запуск SSH отклонён. Проверьте адрес и отпечаток ключа."),
    }
    let mut client = 0u32;
    // SAFETY: the live pipe handle stays owned by pipe and client is writable.
    let ok = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut client) };
    ensure!(ok != 0 && client == id, "Не удалось подтвердить процесс SSH.");
    pipe.write_all(password.as_bytes()).await?;
    pipe.write_all(b"\n").await?;
    drop(pipe);
    let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("Нет канала SSH."))?;
    stdin.write_all(script.as_bytes()).await?;
    stdin.shutdown().await?;
    drop(stdin);
    collect(child).await
}

#[cfg(not(windows))]
async fn authenticated(mut cmd: Command, host: &str, password: &str, script: &str) -> Result<String> {
    // -m contains only the static installer and a validated integer. Feed the
    // password over a private stdio pipe without creating a password file.
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new()?;
    writeln!(file, "bash -s <<'VRCAST_EOF'\n{script}\nVRCAST_EOF")?;
    file.flush()?;
    let mut child = cmd.args(["-pwfile", "/dev/stdin", "-m"]).arg(file.path()).arg(host).spawn()?;
    let mut input = child.stdin.take().ok_or_else(|| anyhow!("Нет канала SSH."))?;
    input.write_all(password.as_bytes()).await?;
    input.write_all(b"\n").await?;
    input.shutdown().await?;
    drop(input);
    collect(child).await
}

async fn run(opts: &Options, server: &mut Value, password: &str, remove: bool) -> Result<String> {
    ensure!(!opts.offline, super::DISABLED);
    ensure!(!password.is_empty() && !password.contains(['\0', '\n', '\r']) && password.len() <= 4096,
        "Укажите допустимый пароль SSH.");
    let plink = opts.tools.plink.as_deref().ok_or_else(|| anyhow!("Компонент SSH не найден."))?;
    let host = servers::host(server).to_owned();
    let user = string(&server["user"]).to_owned();
    validate(&host, &user)?;
    let port = u16::try_from(number(&server["sshPort"])).ok().filter(|v| *v > 0).unwrap_or(22);
    let rtsp = servers::port(server);
    ensure!(rtsp <= 65525, "Для HLS нужен порт RTSP не выше 65525.");
    if string(&server["hostKey"]).is_empty() {
        server["hostKey"] = fingerprint(plink, &host, port, &user).await?.into();
    }
    let key = string(&server["hostKey"]);
    ensure!(valid_fingerprint(key), "Не удалось проверить сохранённый ключ SSH.");
    let mut cmd = process(plink);
    cmd.args(["-ssh", "-batch", "-noagent", "-T", "-P", &port.to_string(), "-l", &user, "-hostkey", key])
        .stdin(Stdio::piped()).stderr(Stdio::null());
    let script = if remove { REMOVE } else { INSTALL };
    let script = format!("VRCAST_MACHINE=1\nVRCAST_PORT={rtsp}\n{}", script.replace("\r\n", "\n"));
    let seconds = if remove { 90 } else { 180 };
    timeout(Duration::from_secs(seconds), authenticated(cmd, &host, password, &script))
        .await.map_err(|_| anyhow!("Истекло время ожидания SSH."))?
}

fn installed(server: &mut Value, answer: &str) -> Result<()> {
    let mut parts = answer.split_ascii_whitespace();
    ensure!(parts.next() == Some("VRCAST_OK"), "Сервер не подтвердил установку.");
    let ip = parts.next().and_then(|v| v.strip_prefix("ip=")).unwrap_or_default();
    let rtsp = parts.next().and_then(|v| v.strip_prefix("port=")?.parse::<u16>().ok());
    let hls = parts.next().and_then(|v| v.strip_prefix("hls=")?.parse::<u16>().ok());
    let key = parts.next().and_then(|v| v.strip_prefix("key=")).unwrap_or_default();
    ensure!(rtsp == Some(servers::port(server)) && hls.is_some_and(|p| p > 0)
        && !key.is_empty() && key.len() <= 4096 && !ip.is_empty(),
        "Сервер не вернул данные подключения.");
    server["publicIp"] = ip.into();
    server["hlsPort"] = hls.unwrap_or_default().into();
    server["publishKey"] = key.into();
    Ok(())
}

pub(super) async fn install(opts: &Options, server: &mut Value, password: &str) -> Result<()> {
    let answer = run(opts, server, password, false).await?;
    installed(server, &answer)
}

pub(super) async fn remove(opts: &Options, server: &mut Value, password: &str) -> Result<()> {
    let answer = run(opts, server, password, true).await?;
    ensure!(answer == "VRCAST_OK removed", "Сервер не подтвердил удаление.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn ssh_identification_output_stays_bounded() {
        assert_eq!(probe_output(&b"small"[..]).await.unwrap(), b"small");
        let large = vec![b'X'; 72_000];
        assert!(probe_output(&large[..]).await.is_err());
    }

    #[test]
    fn only_a_complete_machine_reply_updates_the_server() {
        let mut server = json!({"rtspPort":8554});
        assert!(installed(&mut server, "VRCAST_OK ip=127.0.0.1 port=8554 hls=8564").is_err());
        assert!(server.get("publishKey").is_none());
        let reply = "VRCAST_OK ip=127.0.0.1 port=8554 hls=8564 key=fixture";
        installed(&mut server, reply).unwrap();
        assert_eq!(server["hlsPort"], 8564);
        assert!(validate("-option", "root").is_err());
        assert!(validate("example.invalid", "root\nextra").is_err());
        assert!(valid_fingerprint(&format!("SHA256:{}", "a".repeat(43))));
        assert!(!valid_fingerprint("bad-key"));
    }
}
