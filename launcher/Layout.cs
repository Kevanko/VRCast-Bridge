using System.Reflection;
using System.Security.Cryptography;
using System.Text;

namespace VRCastBridge.Launcher;

// Раскладка программы на диске (подробно — docs/LAYOUT.md):
//
//   <папка программы>\VRCast Bridge.exe
//                     app\<версия>\      — src, public, package.json: то, что исполняет Node
//                     tools\             — ffmpeg, yt-dlp, mediamtx, cloudflared, plink, помощники звука и захвата
//                     runtime\node\      — Node.js
//                     current.txt        — версия, которая последней успешно запустилась
//                     previous.txt       — версия для отката (одна)
//   %LOCALAPPDATA%\VRCastBridge\         — данные пользователя; их лаунчер не переносит и не удаляет
//
// Старая раскладка: runtime\<версия> и node\ и tools\ прямо в папке данных.
// Переход копирует нужное в новое место, а старое удаляет только после того,
// как новая версия успешно поднялась (Commit). До этого старое лежит нетронутым —
// это и есть путь отката.
internal sealed class AppLayout
{
    internal const string PayloadPrefix = "VRCast.Payload.file/";

    internal string ProgramDir { get; }
    internal string DataDir { get; }

    internal AppLayout(string programDir, string dataDir)
    {
        ProgramDir = Path.TrimEndingDirectorySeparator(Path.GetFullPath(programDir));
        DataDir = Path.TrimEndingDirectorySeparator(Path.GetFullPath(dataDir));
    }

    internal string AppRoot => Path.Combine(ProgramDir, "app");
    internal string AppDir(string version) => Path.Combine(AppRoot, version);
    internal string ToolsDir => Path.Combine(ProgramDir, "tools");
    internal string NodeDir => Path.Combine(ProgramDir, "runtime", "node");
    internal string NodeExe => Path.Combine(NodeDir, "node.exe");
    internal string CurrentFile => Path.Combine(ProgramDir, "current.txt");
    internal string PreviousFile => Path.Combine(ProgramDir, "previous.txt");

    // Прежние места (до перехода).
    internal string LegacyToolsDir => Path.Combine(DataDir, "tools");
    internal string LegacyNodeDir => Path.Combine(DataDir, "node");
    internal string LegacyNodeExe => Path.Combine(LegacyNodeDir, "node.exe");
    internal string LegacyRuntimeRoot => Path.Combine(DataDir, "runtime");

    internal string? Current => ReadPointer(CurrentFile);
    internal string? Previous => ReadPointer(PreviousFile);
    internal bool HasApp(string version) => File.Exists(Path.Combine(AppDir(version), "src", "server.js"));

    // Журнал перехода. Отдельный файл: launcher.log перезаписывается при каждом запуске сервера.
    // Тот же формат и каталог (<данные>\logs), что у сервера. Сбои переноса и откат получают код проблемы.
    internal void Log(string message)
    {
        var failed = message.Contains("не скопирован") || message.StartsWith("tools\\") || message.StartsWith("Commit:");
        var rollback = message.Contains("откат на");
        LauncherLog.Write("layout.log", failed || rollback ? "warn" : "info", "раскладка",
            rollback ? "ROLLBACK" : failed ? "MIGRATE_FAILED" : "LAYOUT", message,
            rollback ? "VRC-LAY-002" : message.StartsWith("Commit:") ? "VRC-LAY-003" : failed ? "VRC-LAY-001" : null);
    }

    internal static string? ReadPointer(string file)
    {
        try
        {
            var text = File.ReadAllText(file).Trim();
            return text.Length > 0 && text.IndexOfAny(Path.GetInvalidFileNameChars()) < 0 ? text : null;
        }
        catch { return null; }
    }

    // В Windows новый файл может быть кратко открыт другим процессом
    // без разрешения на переименование. Повторяем только сам перенос.
    private static void Publish(Action move)
    {
        for (var attempt = 0; ; attempt++)
        {
            try { move(); return; }
            catch (Exception e) when (attempt < 5 && e is IOException or UnauthorizedAccessException
                && (e.HResult & 0xffff) is 5 or 32 or 33)
            {
                Thread.Sleep(40 << attempt);
            }
        }
    }

    private static void PublishFile(string destination, Action<string> write, bool replace = true)
    {
        var temporary = destination + "." + Guid.NewGuid().ToString("N") + ".part";
        try
        {
            write(temporary);
            Publish(() => File.Move(temporary, destination, replace));
        }
        finally { if (File.Exists(temporary)) try { File.Delete(temporary); } catch (IOException) { } catch (UnauthorizedAccessException) { } }
    }

    // Запись через временный файл и подмену: указатель всегда целый — либо старый, либо новый.
    internal static void WritePointer(string file, string value)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(file)!);
        PublishFile(file, temporary => File.WriteAllText(temporary, value));
    }

    // Файлы программы (src, public, ...) из ресурсов EXE → app\<версия>\.
    // Распаковка во временную папку и подмена целиком: рядом стоящая рабочая
    // версия не трогается, а оборванная распаковка не оставляет полупапку.
    // Метка .payload хранит хэш содержимого: пересобранный EXE той же версии
    // распакуется заново, а неизменный — нет.
    internal string EnsureApp(Assembly assembly, string version)
    {
        var files = assembly.GetManifestResourceNames()
            .Where(name => name.StartsWith(PayloadPrefix, StringComparison.Ordinal))
            .OrderBy(name => name, StringComparer.Ordinal)
            .Select(name => (Resource: name, Relative: name[PayloadPrefix.Length..].Replace('\\', '/')))
            .ToList();
        if (files.Count == 0) throw new InvalidOperationException("В программе нет встроенных файлов.");

        var buffer = new byte[81920];
        string Fingerprint(string? folder)
        {
            using var hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
            foreach (var (resource, relative) in files)
            {
                hash.AppendData(Encoding.UTF8.GetBytes(relative + "\n"));
                using var input = folder is null
                    ? assembly.GetManifestResourceStream(resource)
                        ?? throw new InvalidOperationException($"Не найден встроенный компонент {resource}")
                    : File.OpenRead(Path.Combine(folder, relative));
                int read;
                while ((read = input.Read(buffer)) > 0) hash.AppendData(buffer.AsSpan(0, read));
            }
            return $"{version}:{Convert.ToHexString(hash.GetHashAndReset())}";
        }
        var stamp = Fingerprint(null);

        var directory = AppDir(version);
        var marker = Path.Combine(directory, ".payload");
        try
        {
            // Сама метка может пережить повреждение server.js или интерфейса.
            if (File.Exists(marker) && File.ReadAllText(marker) == stamp && Fingerprint(directory) == stamp) return directory;
        }
        catch (FileNotFoundException) { }
        catch (DirectoryNotFoundException) { }

        // Соседняя папка с окончанием .tmp могла быть создана не нами.
        var staging = directory + "." + Guid.NewGuid().ToString("N") + ".tmp";
        foreach (var (resource, relative) in files)
        {
            var destination = Path.Combine(staging, Path.Combine(relative.Split('/', StringSplitOptions.RemoveEmptyEntries)));
            Directory.CreateDirectory(Path.GetDirectoryName(destination)!);
            using var input = assembly.GetManifestResourceStream(resource)!;
            using var output = File.Create(destination);
            input.CopyTo(output);
        }
        File.WriteAllText(Path.Combine(staging, ".payload"), stamp);

        Directory.CreateDirectory(AppRoot);
        if (Directory.Exists(directory))
        {
            // Папка могла остаться от недоделанной распаковки или от другой сборки той же версии.
            // При утрате метки или занятом каталоге восстанавливаем только
            // встроенные файлы, метку пишем последней.
            if (CanRemove(directory) && HasPayload(directory))
                try { Directory.Delete(directory, true); } catch { }
            if (Directory.Exists(directory))
            {
                CopyDirectory(staging, directory);
                Directory.Delete(staging, true);
                Log($"app\\{version}: файлы программы восстановлены на месте");
                return directory;
            }
        }
        Publish(() => Directory.Move(staging, directory));
        Log($"app\\{version}: распаковано ({files.Count} файлов)");
        return directory;
    }

    private static void CopyDirectory(string source, string destination)
    {
        foreach (var file in Directory.GetFiles(source, "*", SearchOption.AllDirectories).OrderBy(f => Path.GetFileName(f) == ".payload"))
        {
            var target = Path.Combine(destination, Path.GetRelativePath(source, file));
            Directory.CreateDirectory(Path.GetDirectoryName(target)!);
            File.Copy(file, target, true);
        }
    }

    // Помощники звука и захвата, plink — свои, из ресурсов EXE → tools\.
    // Сторонние утилиты внутрь не встроены, их докачивает сервер.
    internal void EnsureHelpers(Assembly assembly)
    {
        Directory.CreateDirectory(ToolsDir);
        foreach (var (resource, name) in new[]
        {
            ("VRCast.Payload.AudioCapture.exe", "VRCast.AudioCapture.exe"),
            ("VRCast.Payload.WindowCapture.exe", "VRCast.WindowCapture.exe"),
            ("VRCast.Payload.Plink.exe", "plink.exe"),
        })
        {
            using var input = assembly.GetManifestResourceStream(resource);
            if (input is null) continue;
            using var memory = new MemoryStream();
            input.CopyTo(memory);
            var payload = memory.ToArray();
            var destination = Path.Combine(ToolsDir, name);
            try
            {
                if (File.Exists(destination) && File.ReadAllBytes(destination).AsSpan().SequenceEqual(payload)) continue;
                PublishFile(destination, part => File.WriteAllBytes(part, payload));
            }
            catch (Exception error)
            {
                // Файл занят работающим помощником — оставляем прежний, он рабочий.
                Log($"tools\\{name}: {error.Message}");
                if (!File.Exists(destination)) throw;
            }
        }
    }

    // В старой папке tools могут лежать и собственные файлы пользователя.
    private static readonly HashSet<string> LegacyTools = new(StringComparer.OrdinalIgnoreCase)
    {
        "ffmpeg.exe", "ffprobe.exe", "yt-dlp.exe", "cloudflared.exe", "mediamtx.exe", "pinggy.exe", "plink.exe",
        "VRCast.AudioCapture.exe", "VRCast.WindowCapture.exe"
    };

    // Шаг 1 перехода: копируем скачанное в новые места. Ничего не удаляем и не
    // переносим — старая раскладка остаётся целой на случай отката. Повторный
    // запуск (в том числе после обрыва посреди копирования) безопасен: файл
    // копируется под именем .part и ставится на место переименованием, готовые
    // не трогаются.
    internal int MigrateCopy()
    {
        var copied = 0;
        if (Directory.Exists(LegacyToolsDir))
        {
            foreach (var file in Directory.GetFiles(LegacyToolsDir))
            {
                var name = Path.GetFileName(file);
                if (!LegacyTools.Contains(name)) continue;
                if (CopyIfMissing(file, Path.Combine(ToolsDir, name))) copied++;
            }
        }
        if (File.Exists(LegacyNodeExe) && CopyIfMissing(LegacyNodeExe, NodeExe)) copied++;
        if (copied > 0) Log($"переход: скопировано файлов — {copied}");
        return copied;
    }

    // Заменяем только после успешной проверки источника и отказа целевой копии.
    internal bool RestoreNode(string source) => CopyIfMissing(source, NodeExe, replace: true);

    private bool CopyIfMissing(string source, string destination, bool replace = false)
    {
        try
        {
            if (!replace && File.Exists(destination)) return false; // уже есть (возможно, новее) — не трогаем
            Directory.CreateDirectory(Path.GetDirectoryName(destination)!);
            PublishFile(destination, part => File.Copy(source, part), replace);
            return true;
        }
        catch (Exception error)
        {
            // Не вышло (нет места, файл занят) — не страшно: сервер докачает недостающее.
            Log($"переход: не скопирован {Path.GetFileName(source)}: {error.Message}");
            return false;
        }
    }

    // Куда откатиться, если версия `failed` не поднялась: предыдущая версия в
    // новой раскладке, а если её нет — программа из старой раскладки (runtime\<версия>).
    internal string? RollbackTarget(string failed)
    {
        foreach (var version in new[] { Current, Previous })
            if (version is not null && !string.Equals(version, failed, StringComparison.OrdinalIgnoreCase) && HasApp(version))
                return AppDir(version);
        try
        {
            if (Directory.Exists(LegacyRuntimeRoot))
                return Directory.GetDirectories(LegacyRuntimeRoot)
                    .Where(directory => File.Exists(Path.Combine(directory, "src", "server.js")))
                    .OrderByDescending(directory => Directory.GetLastWriteTimeUtc(directory))
                    .FirstOrDefault();
        }
        catch { }
        return null;
    }

    // Шаг 2: версия `version` успешно поднялась. Только теперь current
    // переключается на неё (старая становится previous), лишние версии
    // удаляются, а перенесённое из старой раскладки стирается.
    internal void Commit(string version, bool keepLegacyNode = false)
    {
        var current = Current;
        if (!string.Equals(current, version, StringComparison.OrdinalIgnoreCase))
        {
            if (current is not null && HasApp(current)) WritePointer(PreviousFile, current);
            WritePointer(CurrentFile, version);
            Log($"current: {current ?? "нет"} -> {version}");
        }
        PruneApps(version);
        RemoveMigratedLegacy(keepLegacyNode);
    }

    // Установку можно направить в саму папку данных или внутрь старой
    // раскладки. Не удаляем корни, их родителей и содержимое через junction.
    private bool CanRemove(string directory)
    {
        var path = new DirectoryInfo(directory);
        foreach (var root in new[] { ProgramDir, DataDir })
        {
            var relative = Path.GetRelativePath(path.FullName, root);
            if (!Path.IsPathRooted(relative) && relative != ".."
                && !relative.StartsWith(".." + Path.DirectorySeparatorChar, StringComparison.Ordinal)) return false;
        }
        return !HasLink(path);
    }

    private static bool HasLink(DirectoryInfo path)
    {
        for (var parent = path; parent != null; parent = parent.Parent)
            if ((parent.Attributes & FileAttributes.ReparsePoint) != 0) return true;
        return false;
    }

    private static bool HasPayload(string directory)
    {
        var version = Path.GetFileName(directory);
        var marker = new FileInfo(Path.Combine(directory, ".payload"));
        if (!Version.TryParse(version, out _) || !marker.Exists || marker.Length != version.Length + 1 + 64) return false;
        var stamp = File.ReadAllText(marker.FullName);
        return stamp.StartsWith(version + ":", StringComparison.Ordinal)
            && stamp[(version.Length + 1)..].All(char.IsAsciiHexDigit);
    }

    private void PruneApps(string version)
    {
        try
        {
            if (!Directory.Exists(AppRoot)) return;
            var keep = new HashSet<string>(StringComparer.OrdinalIgnoreCase) { version };
            if (Previous is { } previous) keep.Add(previous);
            foreach (var directory in Directory.GetDirectories(AppRoot))
            {
                if (keep.Contains(Path.GetFileName(directory)) || !CanRemove(directory) || !HasPayload(directory)) continue;
                try { Directory.Delete(directory, true); Log($"удалена старая версия {Path.GetFileName(directory)}"); } catch { }
            }
        }
        catch { }
    }

    // Удаляем из старых мест только то, что уже лежит в новых. Остальное
    // (чужие файлы, то, что не скопировалось) остаётся как есть.
    private void RemoveMigratedLegacy(bool keepLegacyNode)
    {
        try
        {
            if (!string.Equals(LegacyToolsDir, ToolsDir, StringComparison.OrdinalIgnoreCase)
                && Directory.Exists(LegacyToolsDir) && CanRemove(LegacyToolsDir) && !HasLink(new DirectoryInfo(ToolsDir)))
            {
                foreach (var file in Directory.GetFiles(LegacyToolsDir))
                {
                    var name = Path.GetFileName(file);
                    var partial = name.EndsWith(".part", StringComparison.OrdinalIgnoreCase)
                        && (LegacyTools.Contains(name[..^5]) || LegacyTools.Contains(name[..^5] + ".exe"));
                    if (partial || (LegacyTools.Contains(name) && File.Exists(Path.Combine(ToolsDir, name))))
                        try { File.Delete(file); } catch { }
                }
                try { Directory.Delete(LegacyToolsDir); } catch { } // не пуста — остаётся
            }
            if (!keepLegacyNode && File.Exists(NodeExe) && Directory.Exists(LegacyNodeDir)
                && CanRemove(LegacyNodeDir) && !HasLink(new DirectoryInfo(NodeDir)))
                try { File.Delete(LegacyNodeExe); Directory.Delete(LegacyNodeDir); } catch { }
            // Старая программа (runtime\<версия>) нужна была только для отката.
            if (Directory.Exists(LegacyRuntimeRoot) && CanRemove(LegacyRuntimeRoot))
            {
                foreach (var directory in Directory.GetDirectories(LegacyRuntimeRoot))
                {
                    if (!Version.TryParse(Path.GetFileName(directory), out _) || !CanRemove(directory)
                        || !File.Exists(Path.Combine(directory, "src", "server.js"))
                        || !File.Exists(Path.Combine(directory, "public", "index.html"))) continue;
                    try { Directory.Delete(directory, true); } catch { }
                }
                try { Directory.Delete(LegacyRuntimeRoot); Log("удалена старая раскладка runtime\\"); } catch { }
            }
        }
        catch { }
    }
}
