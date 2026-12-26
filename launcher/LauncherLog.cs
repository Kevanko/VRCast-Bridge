using System.Text;
using System.Text.RegularExpressions;

namespace VRCastBridge.Launcher;

// Журналы лаунчера в том же виде, что и у сервера (src/logging.js), и в том же каталоге:
//   <данные>\logs\launcher.log, layout.log, crash.log
//   2026-10-26 19:00:47.381 warn  лаунчер   SERVER_FAILED — текст [VRC-LNC-001]
// Коды проблем (VRC-область-номер) описаны в src/diagnostics.js: окно «Журнал» и отчёт для помощи
// показывают по ним «что случилось» и «что делать».
internal static class LauncherLog
{
    private static readonly object Gate = new();
    private const long MaxBytes = 256 * 1024;
    private const int Generations = 3;
    private static bool _migrated;

    internal static string Dir => Path.Combine(Program.DataDir, "logs");

    // Прежние версии писали журналы прямо в каталог данных: переносим, ничего не теряя.
    private static void MigrateOnce()
    {
        if (_migrated) return;
        _migrated = true;
        try
        {
            Directory.CreateDirectory(Dir);
            foreach (var name in new[] { "launcher.log", "layout.log", "crash.log" })
            {
                var old = Path.Combine(Program.DataDir, name);
                var target = Path.Combine(Dir, name);
                if (!File.Exists(old)) continue;
                if (File.Exists(target)) File.Delete(old); else File.Move(old, target);
            }
        }
        catch { }
    }

    private static readonly (Regex Pattern, string Replacement)[] Rules =
    {
        (new Regex(@"//[^/@\s""']+@", RegexOptions.Compiled), "//***@"),
        (new Regex(@"(?i)\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}", RegexOptions.Compiled), "$1 ***"),
        (new Regex(@"(?i)((?:^|[?&;\s,{(])(?:[\w-]*(?:token|secret|passw(?:or)?d|signature|api[_-]?key|session|cookie)[\w-]*|key|sig|pwd|pin|auth))=[^&\s""',;)}]+", RegexOptions.Compiled), "$1=***"),
        (new Regex(@"(?i)([A-Za-z]:[\\/]Users[\\/])(?:[^\\/""'|:*?<>\r\n]+(?=[\\/])|[^\\/\s""'|:*?<>]+)", RegexOptions.Compiled), "$1%USER%"),
        (new Regex(@"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", RegexOptions.Compiled), "***@***"),
    };

    internal static string Redact(string text)
    {
        foreach (var (pattern, replacement) in Rules) text = pattern.Replace(text, replacement);
        return text;
    }

    internal static string Format(string level, string component, string evt, string message, string? code = null)
    {
        var one = Regex.Replace(message, @"\r?\n+", " ⏎ ").TrimEnd();
        return Redact($"{DateTime.Now:yyyy-MM-dd HH:mm:ss.fff} {level,-5} {component,-9} {evt} — {one}{(code is null ? "" : $" [{code}]")}");
    }

    // file — launcher.log | layout.log | crash.log
    internal static void Write(string file, string level, string component, string evt, string message, string? code = null)
    {
        try
        {
            lock (Gate)
            {
                MigrateOnce();
                Directory.CreateDirectory(Dir);
                var path = Path.Combine(Dir, file);
                if (File.Exists(path) && new FileInfo(path).Length > MaxBytes) Rotate(path);
                File.AppendAllText(path, Format(level, component, evt, message, code) + Environment.NewLine, Encoding.UTF8);
            }
        }
        catch { }
    }

    private static void Rotate(string path)
    {
        for (var i = Generations - 1; i >= 1; i--)
        {
            var from = i == 1 ? path : $"{path}.{i - 1}";
            var to = $"{path}.{i}";
            try { if (File.Exists(to)) File.Delete(to); if (File.Exists(from)) File.Move(from, to); } catch { }
        }
    }

    internal static string Tail(string file, int lines)
    {
        try
        {
            MigrateOnce();
            var path = Path.Combine(Dir, file);
            return File.Exists(path) ? string.Join(Environment.NewLine, File.ReadAllLines(path).TakeLast(lines)) : "";
        }
        catch { return ""; }
    }

    // Отчёт, когда сервер не поднялся и обычный «Отчёт для помощи» из интерфейса недоступен.
    internal static string BuildReport(string error, string? code)
    {
        var sb = new StringBuilder();
        sb.AppendLine($"ОТЧЁТ ДЛЯ ПОМОЩИ (запуск не удался) · VRCast Bridge {Program.AppVersion} · {DateTime.UtcNow:O}");
        sb.AppendLine($"Система: {Environment.OSVersion} · {(Environment.Is64BitOperatingSystem ? "x64" : "x86")} · .NET {Environment.Version}");
        sb.AppendLine($"Папка программы: {Program.Layout.ProgramDir} · данные: {Program.DataDir}");
        sb.AppendLine();
        sb.AppendLine($"== Ошибка{(code is null ? "" : $" [{code}] — подробности в каталоге диагностики (src/diagnostics.js)")}");
        sb.AppendLine(error);
        foreach (var name in new[] { "launcher.log", "layout.log", "crash.log" })
        {
            sb.AppendLine().AppendLine($"== {name}");
            var tail = Tail(name, name == "crash.log" ? 60 : 40);
            sb.AppendLine(tail.Length > 0 ? tail : "(пусто)");
        }
        var serverLog = Tail("vrcast.log", 40);
        if (serverLog.Length > 0) sb.AppendLine().AppendLine("== vrcast.log (хвост)").AppendLine(serverLog);
        return Redact(sb.ToString());
    }
}
