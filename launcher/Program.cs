using System.Diagnostics;
using System.IO.Compression;
using System.Net;
using System.Security.Cryptography;
using System.Net.Http;
using System.Runtime.InteropServices;
using System.Text.Json;
using Microsoft.Web.WebView2.Core;
using Microsoft.Web.WebView2.WinForms;

namespace VRCastBridge.Launcher;

internal static class Program
{
    private static bool noWindow;
    // Порт меняют в настройках на ходу, поэтому адрес считается каждый раз —
    // тем же порядком, что и у сервера: VRCAST_PORT, порт из настроек, 4717.
    internal static string AppUrl => $"http://127.0.0.1:{CurrentPort()}/";
    // Адрес меняется вместе с портом. Прокси и переходы наружу пульту не нужны.
    private static readonly HttpClient LocalHttp = new(new HttpClientHandler
    {
        UseProxy = false, AllowAutoRedirect = false, UseCookies = false
    });
    private static int CurrentPort()
    {
        if (int.TryParse(Environment.GetEnvironmentVariable("VRCAST_PORT"), out var fromEnv) && fromEnv is >= 1024 and <= 65400) return fromEnv;
        try
        {
            var file = Path.Combine(Program.DataDir, "config.json");
            using var document = JsonDocument.Parse(File.ReadAllText(file));
            if (document.RootElement.TryGetProperty("port", out var port) && port.TryGetInt32(out var saved) && saved is >= 1024 and <= 65400) return saved;
        }
        catch { }
        return 4717;
    }
    // Версию берём у самой сборки. Раньше она стояла здесь числом и однажды
    // разошлась с номером сборки: программа распаковывалась в папку старой
    // версии, а готовность сервера проверялась сравнением версий — совпадения
    // не наступало никогда, и запуск полторы минуты висел на заставке, после
    // чего сообщал «сервер не запустился». Теперь разойтись нечему.
    internal static readonly string AppVersion = typeof(Program).Assembly.GetName().Version is { } number
        ? $"{number.Major}.{number.Minor}.{number.Build}"
        : "0.0.0";

    // Папка данных пользователя. VRCAST_DATA_DIR — для проверок на копии каталогов,
    // а не на живых данных.
    internal static string DataDir { get; } = Environment.GetEnvironmentVariable("VRCAST_DATA_DIR") is { Length: > 0 } customData
        ? customData
        : Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "VRCastBridge");

    // Папка программы: где стоит установленный EXE; при запуске без установки — внутри данных.
    internal static AppLayout Layout { get; } = new(ResolveProgramDir(), DataDir);
    private static string ResolveProgramDir()
    {
        if (Environment.GetEnvironmentVariable("VRCAST_PROGRAM_DIR") is { Length: > 0 } custom) return custom;
        var exeFolder = Path.GetDirectoryName(Environment.ProcessPath ?? Application.ExecutablePath);
        return exeFolder is not null && File.Exists(Path.Combine(exeFolder, InstalledMarker))
            ? exeFolder
            : Path.Combine(DataDir, "program");
    }

    [STAThread]
    private static void Main(string[] args)
    {
        ApplicationConfiguration.Initialize();
        // Раньше при сбое вылезало системное окно «Unhandled exception» без
        // подробностей. Теперь причина пишется в файл и видна в сообщении.
        Application.SetUnhandledExceptionMode(UnhandledExceptionMode.CatchException);
        Application.ThreadException += (_, error) => ReportCrash(error.Exception);
        AppDomain.CurrentDomain.UnhandledException += (_, error) => ReportCrash(error.ExceptionObject as Exception);
        TaskScheduler.UnobservedTaskException += (_, error) => { LogCrash(error.Exception); error.SetObserved(); };
        noWindow = args.Any(arg => arg.Equals("--no-browser", StringComparison.OrdinalIgnoreCase));
        // Не обращаться к 4717 при неверном явном порте: там может работать
        // другая копия, а Node получил бы совсем другой адрес.
        var specifiedPort = Environment.GetEnvironmentVariable("VRCAST_PORT");
        if (!string.IsNullOrEmpty(specifiedPort)
            && (!int.TryParse(specifiedPort, out var port) || port is < 1024 or > 65400))
        {
            ShowError("VRCAST_PORT должен быть от 1024 до 65400.", "VRC-PRT-001");
            return;
        }
        // Подготовка раскладки без запуска сервера: нужна проверке перехода на копии
        // каталогов (--commit — как после успешного первого запуска).
        if (args.Any(arg => arg.Equals("--prepare", StringComparison.OrdinalIgnoreCase)))
        {
            try
            {
                PrepareLayout();
                if (args.Any(arg => arg.Equals("--commit", StringComparison.OrdinalIgnoreCase))) Layout.Commit(AppVersion);
            }
            catch (Exception error) { LogCrash(error); Environment.ExitCode = 1; }
            return;
        }
        // Пока программа не установлена, файл работает установщиком: спрашивает
        // папку и ярлык, ставит себя туда и запускает уже оттуда.
        // Тихая установка: нужна для проверки в чистой системе и для тех, кто
        // ставит программу скриптом.
        if (args.Any(arg => arg.Equals("--install", StringComparison.OrdinalIgnoreCase)))
        {
            SilentInstall();
            return;
        }
        if (!noWindow && !IsInstalled() && !args.Any(arg => arg.Equals("--run", StringComparison.OrdinalIgnoreCase)))
        {
            Application.Run(new SetupWindow());
            return;
        }
        // Если уже запущена ДРУГАЯ версия, новый запуск её закрывает и продолжает:
        // иначе после обновления снова открывалось старое окно, и выглядело это
        // так, будто обновление не сработало.
        // После самообновления новую версию запускает старая и сразу закрывается.
        // Ждём, пока она отпустит блокировку одного экземпляра, — иначе новая
        // решила бы, что программа уже открыта, и молча вышла.
        Mutex singleInstance;
        bool firstInstance;
        var afterUpdate = args.Any(arg => arg.Equals("--after-update", StringComparison.OrdinalIgnoreCase));
        if (afterUpdate)
        {
            singleInstance = new Mutex(false, "Local\\VRCastBridge.Desktop");
            try { firstInstance = singleInstance.WaitOne(TimeSpan.FromSeconds(20)); }
            catch (AbandonedMutexException) { firstInstance = true; }
        }
        else singleInstance = new Mutex(true, "Local\\VRCastBridge.Desktop", out firstInstance);
        if (!firstInstance && !noWindow)
        {
            var runningVersion = GetServerVersion().GetAwaiter().GetResult();
            if (runningVersion is not null && runningVersion != AppVersion)
            {
                // Идущий эфир не рвём без спроса: человек может вещать прямо сейчас.
                if (IsBroadcasting().GetAwaiter().GetResult()
                    && MessageBox.Show(
                        $"Открыта версия {runningVersion}, и в ней идёт эфир.\nЗакрыть её и запустить {AppVersion}?",
                        "VRCast Bridge", MessageBoxButtons.YesNo, MessageBoxIcon.Question) != DialogResult.Yes)
                {
                    singleInstance.Dispose();
                    return;
                }
                ShutdownServer();
                for (var attempt = 0; attempt < 60 && GetServerVersion().GetAwaiter().GetResult() is not null; attempt++)
                    Thread.Sleep(200);
                singleInstance.Dispose();
                singleInstance = new Mutex(true, "Local\\VRCastBridge.Desktop", out firstInstance);
            }
            if (!firstInstance)
            {
                // Окно первой копии может быть спрятано в трей — у скрытого окна
                // нет MainWindowHandle, и поиск по процессу его не находит.
                // Поэтому просим его показаться своим сообщением; разрешение
                // на передний план отдаём заранее, иначе Windows его не пустит.
                AllowSetForegroundWindow(-1);
                PostMessage(new IntPtr(0xffff), ShowWindowMessage, IntPtr.Zero, IntPtr.Zero);
                FocusRunningWindow();
                singleInstance.Dispose();
                return;
            }
        }
        using var instanceLock = singleInstance;
        string appDirectory;
        try { appDirectory = PrepareLayout(); }
        catch (Exception error)
        {
            ShowError($"Не удалось подготовить файлы программы:\n{error.Message}", "VRC-LAY-003");
            return;
        }
        CleanupOrphanHelpers();
        // Окно открывается сразу, а сервер поднимается в фоне: раньше программа
        // молча висела на заставке, пока он готовился, и это выглядело зависанием.
        var подготовка = Task.Run(async () =>
        {
            // Сбой подготовки — это сообщение в окне, а не падение всей программы.
            try { return await EnsureServer(appDirectory, afterUpdate); }
            catch (Exception error) { LogCrash(error); return null; }
        });
        if (noWindow)
        {
            if (подготовка.GetAwaiter().GetResult() is null) Environment.ExitCode = 1;
            return;
        }
        Application.Run(new MainWindow(подготовка));
    }

    // Раскладка на диске (docs/LAYOUT.md): сначала переносим скачанное из старых
    // мест (копированием), затем распаковываем программу в app\<версия>\ и
    // помощников в tools\. Всё идемпотентно: повторный запуск ничего не ломает.
    private static string PrepareLayout()
    {
        var assembly = typeof(Program).Assembly;
        Layout.MigrateCopy();
        var directory = Layout.EnsureApp(assembly, AppVersion);
        Layout.EnsureHelpers(assembly);
        return directory;
    }

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern bool SetForegroundWindow(IntPtr window);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern uint RegisterWindowMessage(string name);
    [DllImport("user32.dll")]
    private static extern bool PostMessage(IntPtr window, uint message, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")]
    private static extern bool AllowSetForegroundWindow(int processId);

    // «Покажись»: вторая копия шлёт его всем окнам верхнего уровня, в том
    // числе скрытым, и главное окно из трея разворачивается.
    internal static readonly uint ShowWindowMessage = RegisterWindowMessage("VRCastBridge.ShowWindow");
    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern bool ShowWindow(IntPtr window, int command);

    private static void FocusRunningWindow()
    {
        try
        {
            var mine = Environment.ProcessId;
            foreach (var process in Process.GetProcessesByName("VRCast Bridge"))
            {
                if (process.Id == mine || process.MainWindowHandle == IntPtr.Zero) continue;
                ShowWindow(process.MainWindowHandle, 9); // SW_RESTORE
                SetForegroundWindow(process.MainWindowHandle);
                return;
            }
        }
        catch { }
    }

    internal const string InstalledMarker = "vrcast.installed";

    // Где программа уже стоит. Без этой записи скачанный файл предлагал папку
    // по умолчанию, человек соглашался — и на диске оказывалось две программы:
    // новая рядом со старой, а ярлык вёл на старую.
    internal static string InstallRecordPath => Path.Combine(
        Program.DataDir, "install.txt");

    internal static string? KnownInstallFolder()
    {
        try
        {
            var folder = File.ReadAllText(InstallRecordPath).Trim();
            return Directory.Exists(folder) ? folder : null;
        }
        catch { return null; }
    }

    internal static void RememberInstallFolder(string folder)
    {
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(InstallRecordPath)!);
            File.WriteAllText(InstallRecordPath, folder);
        }
        catch { }
    }

    internal static string DefaultInstallFolder => Path.Combine(
        Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs", "VRCast Bridge");

    internal static void SilentInstall()
    {
        try
        {
            var target = KnownInstallFolder() ?? DefaultInstallFolder;
            Directory.CreateDirectory(target);
            var source = Environment.ProcessPath ?? Application.ExecutablePath;
            var destination = Path.Combine(target, "VRCast Bridge.exe");
            if (!string.Equals(source, destination, StringComparison.OrdinalIgnoreCase))
                File.Copy(source, destination, true);
            File.WriteAllText(Path.Combine(target, InstalledMarker), DateTime.Now.ToString("s"));
            RememberInstallFolder(target);
            SetupWindow.MakeShortcut(destination, Environment.SpecialFolder.DesktopDirectory);
            SetupWindow.MakeShortcut(destination, Environment.SpecialFolder.Programs);
            Process.Start(new ProcessStartInfo(destination) { WorkingDirectory = target, UseShellExecute = true });
        }
        catch (Exception error) { LogCrash(error); }
    }

    internal static string CrashLogPath => Path.Combine(LauncherLog.Dir, "crash.log");

    internal static void LogCrash(Exception? error)
    {
        if (error is null) return;
        LauncherLog.Write("crash.log", "error", "лаунчер", "CRASH",
            $"[{AppVersion}] {error.GetType().Name}: {error.Message}{Environment.NewLine}{error.StackTrace}", "VRC-LNC-003");
    }

    private static void ReportCrash(Exception? error)
    {
        LogCrash(error);
        if (noWindow) { Environment.ExitCode = 1; return; }
        var текст = error is null ? "Неизвестная ошибка." : $"{error.GetType().Name}: {error.Message}";
        try
        {
            var answer = MessageBox.Show($"Сбой в программе.{Environment.NewLine}{Environment.NewLine}{текст}{Environment.NewLine}{Environment.NewLine}Код проблемы: VRC-LNC-003. Подробности записаны в {CrashLogPath}{Environment.NewLine}{Environment.NewLine}Скопировать отчёт для помощи в буфер обмена?",
                "VRCast Bridge", MessageBoxButtons.YesNo, MessageBoxIcon.Error);
            if (answer == DialogResult.Yes) Clipboard.SetText(LauncherLog.BuildReport(текст, "VRC-LNC-003"));
        }
        catch { }
    }

    internal static bool IsInstalled()
    {
        var folder = Path.GetDirectoryName(Environment.ProcessPath ?? Application.ExecutablePath);
        return folder is not null && File.Exists(Path.Combine(folder, InstalledMarker));
    }

    internal static Action<string>? BootStatus;

    // Группа процессов сервера. Привязываем её сразу при запуске node, до того
    // как он поднимет mediamtx и ffmpeg: тогда все дочерние процессы попадают в
    // группу и гибнут вместе с приложением — хоть при закрытии, хоть при снятии
    // через диспетчер задач. Раньше привязка ждала готовности сервера, и
    // запущенные на старте mediamtx/ffmpeg в группу не попадали — оставались
    // висеть после закрытия.
    internal static ChildProcessJob? ServerJob;

    private static async Task<Process?> EnsureServer(string appDirectory, bool afterUpdate)
    {
        var existingVersion = await GetServerVersion();
        if (existingVersion is not null)
        {
            ShutdownServer();
            for (var attempt = 0; attempt < 30 && await GetServerVersion() is not null; attempt++)
                await Task.Delay(100);
            if (await GetServerVersion() is not null)
            {
                ShowError($"Порт {CurrentPort()} занят старой версией VRCast Bridge. Закройте её через Диспетчер задач и повторите запуск.", "VRC-PRT-001");
                return null;
            }
        }

        var nodePath = FindNode();
        if (nodePath is null)
        {
            if (Environment.GetEnvironmentVariable("VRCAST_NO_TOOL_DOWNLOAD") == "1")
            {
                ShowError("Не найден рабочий Node.js 20 или новее. Автозагрузка отключена.", "VRC-LNC-002");
                return null;
            }
            BootStatus?.Invoke("Устанавливаю Node.js…");
            nodePath = await DownloadNode();
            if (nodePath is null)
            {
                ShowError("Не удалось скачать Node.js. Проверьте интернет или установите Node.js 20 вручную.", "VRC-LNC-002");
                return null;
            }
        }

        // VRCAST_TEST_BREAK_NEW — только для проверки отката: «новая» версия не стартует.
        var first = await StartServer(nodePath, appDirectory, Environment.GetEnvironmentVariable("VRCAST_TEST_BREAK_NEW") == "1");
        if (first.Server is not null)
        {
            // Новая версия поднялась: только теперь current переключается на неё,
            // а перенесённое из старой раскладки удаляется.
            try
            {
                Layout.Commit(AppVersion, keepLegacyNode: nodePath != Layout.NodeExe);
                // Только собственная новая версия подтвердила запуск. При откате
                // к прежнему серверу оставляем прежний EXE рядом для восстановления.
                if (afterUpdate && Environment.ProcessPath is { } exe) _ = RemovePreviousExe(exe + ".old");
            }
            catch (Exception error) { Layout.Log($"Commit: {error.Message}"); }
            return first.Server;
        }

        // Не поднялась — возвращаемся на прежнюю версию (или на старую раскладку).
        var fallback = Layout.RollbackTarget(AppVersion);
        if (fallback is not null)
        {
            Layout.Log($"версия {AppVersion} не поднялась ({first.Error.Replace(Environment.NewLine, " | ")}); откат на {fallback}");
            BootStatus?.Invoke("Новая версия не запустилась — возвращаю прежнюю…");
            var second = await StartServer(nodePath, fallback, false);
            if (second.Server is not null) return second.Server;
        }
        ShowError(first.Error, "VRC-LNC-001");
        return null;
    }

    private static async Task RemovePreviousExe(string old)
    {
        for (var attempt = 0; attempt < 30 && File.Exists(old); attempt++)
        {
            try { File.Delete(old); return; }
            catch { await Task.Delay(1000); }
        }
    }

    private static async Task<(Process? Server, string Error)> StartServer(string nodePath, string appDirectory, bool breakForTest)
    {
        var serverFile = Path.Combine(appDirectory, "src", "server.js");
        if (!File.Exists(serverFile))
            return (null, "Не найден файл src\\server.js. Положите VRCast Bridge.exe в корневую папку приложения.");

        Process? server;
        try
        {
            var startInfo = new ProcessStartInfo
            {
                FileName = nodePath,
                Arguments = breakForTest ? "\"src\\no-such-file.js\"" : "\"src\\server.js\"",
                WorkingDirectory = appDirectory,
                UseShellExecute = false,
                CreateNoWindow = true,
                WindowStyle = ProcessWindowStyle.Hidden,
                RedirectStandardError = true,
                RedirectStandardOutput = true,
                // Сервер пишет по-русски в UTF-8. Без явной кодировки журнал
                // превращался в нечитаемую кашу, и разбирать сбои было нечем.
                StandardOutputEncoding = System.Text.Encoding.UTF8,
                StandardErrorEncoding = System.Text.Encoding.UTF8
            };
            // Путь к своему EXE нужен серверу, чтобы поставить обновление.
            startInfo.EnvironmentVariables["VRCAST_EXE"] = Environment.ProcessPath ?? Application.ExecutablePath;
            // Где искать утилиты и где данные — решает лаунчер, а не догадки сервера.
            startInfo.EnvironmentVariables["VRCAST_TOOLS_DIR"] = Layout.ToolsDir;
            startInfo.EnvironmentVariables["VRCAST_DATA_DIR"] = DataDir;
            server = Process.Start(startInfo);
            // Привязываем к группе процессов немедленно — до того, как node
            // успеет породить mediamtx и ffmpeg. Тогда и они попадут в группу.
            if (server is not null)
            {
                try { ServerJob = ChildProcessJob.Attach(server); } catch { }
            }
            // Вывод сервера пишем в файл: если он не поднимется, причина видна,
            // а не теряется вместе с невидимым окном консоли.
            if (server is not null)
            {
                LauncherLog.Write("launcher.log", "info", "лаунчер", "SERVER_SPAWN", $"запуск сервера {AppVersion}: node {nodePath} · {appDirectory}");
                // Вывод сервера в launcher.log: stderr целиком (там падения node), stdout — только
                // первые строки старта. Дальше сервер пишет сам в vrcast.log — дублей не нужно.
                var stdoutLines = 0;
                server.OutputDataReceived += (_, args) =>
                {
                    if (args.Data is null || Interlocked.Increment(ref stdoutLines) > 40) return;
                    LauncherLog.Write("launcher.log", "info", "сервер", "SERVER_OUT", args.Data);
                };
                server.ErrorDataReceived += (_, args) =>
                {
                    if (args.Data is null) return;
                    LauncherLog.Write("launcher.log", "warn", "сервер", "SERVER_STDERR", args.Data);
                };
                server.BeginOutputReadLine();
                server.BeginErrorReadLine();
            }
        }
        catch (Exception error)
        {
            return (null, $"Не удалось запустить сервер:\n{error.Message}");
        }

        BootStatus?.Invoke("Запускаю сервер…");
        var запуск = Stopwatch.StartNew();
        while (запуск.Elapsed < TimeSpan.FromSeconds(110))
        {
            if (await IsReady()) { LauncherLog.Write("launcher.log", "info", "лаунчер", "SERVER_READY", $"сервер {AppVersion} ответил за {запуск.Elapsed.TotalSeconds:F1} с"); return (server, string.Empty); }
            if (server?.HasExited == true) break;
            // Дольше десяти секунд — значит что-то идёт не так, как обычно.
            // Показываем счётчик, чтобы было видно: программа жива и ждёт.
            var секунд = (int)запуск.Elapsed.TotalSeconds;
            if (секунд >= 10) BootStatus?.Invoke($"Запускаю сервер — {секунд} с");
            await Task.Delay(120);
        }

        var tail = string.Empty;
        try
        {
            tail = LauncherLog.Tail("launcher.log", 6);
            LauncherLog.Write("launcher.log", "error", "лаунчер", "SERVER_FAILED", $"сервер {AppVersion} не поднялся за {запуск.Elapsed.TotalSeconds:F0} с{(server?.HasExited == true ? $", процесс завершился с кодом {server.ExitCode}" : ", процесс не ответил")} · последние строки: {tail.Replace(Environment.NewLine, " | ")}", "VRC-LNC-001");
        }
        catch { }
        // Не поднялся — гасим, чтобы не держал порт перед откатом.
        try { if (server is { HasExited: false }) server.Kill(true); } catch { }
        ServerJob?.Dispose();
        ServerJob = null;
        return (null, "Сервер не запустился." + (tail.Length > 0 ? Environment.NewLine + Environment.NewLine + tail : Environment.NewLine + Environment.NewLine + "Проверьте интернет: при первом запуске догружаются компоненты."));
    }

    private static void CleanupOrphanHelpers()
    {
        // mediamtx может стоять у человека и сам по себе — убиваем только тот,
        // что лежит в нашей папке компонентов.
        // Разделитель в конце: иначе «VRCastBridge» совпадал бы и с «VRCastBridgeOld».
        // Наши папки: данные (старая раскладка), tools и runtime рядом с программой.
        var наши = new[] { DataDir, Layout.ToolsDir, Path.Combine(Layout.ProgramDir, "runtime") }
            .Select(path => path.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar).ToArray();
        // Трогаем только то, что запущено из нашей папки компонентов. Не «рядом
        // с EXE»: программу держат и в Загрузках, и на рабочем столе, и там
        // проверка по префиксу снимала бы чужой ffmpeg из любой подпапки.
        // Даже свои хелперы: одноимённый процесс мог запустить
        // другой пользователь Windows, другая копия программы или вообще чужой
        // бинарник — раньше их снимали по одному имени. Путь не прочитался
        // (чужой сеанс, нет прав) — значит, не наш, не трогаем.
        foreach (var name in new[] { "VRCast.AudioCapture", "VRCast.WindowCapture", "mediamtx", "ffmpeg" })
        {
            foreach (var process in Process.GetProcessesByName(name))
            {
                var путь = string.Empty;
                try { путь = process.MainModule?.FileName ?? string.Empty; } catch { }
                if (!наши.Any(папка => путь.StartsWith(папка, StringComparison.OrdinalIgnoreCase))) { process.Dispose(); continue; }
                try { process.Kill(true); process.WaitForExit(1500); }
                catch { }
                finally { process.Dispose(); }
            }
        }
    }

    // Node нужен для работы сервера. Если его нет в системе, скачиваем
    // официальную сборку в папку данных — ставить ничего не требуется.
    private static async Task<string?> DownloadNode()
    {
        var root = Layout.NodeDir;
        var ready = Path.Combine(root, "node.exe");
        var archive = Path.Combine(root, Path.GetRandomFileName());
        var unpacked = Path.Combine(root, Path.GetRandomFileName() + ".exe");
        try
        {
            Directory.CreateDirectory(root);
            using var http = new HttpClient { Timeout = TimeSpan.FromMinutes(10) };
            http.DefaultRequestHeaders.Add("User-Agent", "VRCast-Bridge");
            const string url = "https://nodejs.org/dist/v22.11.0/node-v22.11.0-win-x64.zip";
            // https://nodejs.org/en/blog/release/v22.11.0#shasums
            const string zipHash = "905373A059AECAF7F48C1CE10FFBD5334457CA00F678747F19DB5EA7D256C236";
            const string nodeHash = "7447C4ECE014AA41FB2FF866C993C708E5A8213A00913CC2AC5049EA3FFC230D";
            using var timeout = new CancellationTokenSource(TimeSpan.FromMinutes(10));
            // Показываем мегабайты: «устанавливаю» без единой цифры выглядело
            // зависанием, а файл здесь под тридцать мегабайт.
            using (var response = await http.GetAsync(url, HttpCompletionOption.ResponseHeadersRead, timeout.Token))
            {
                response.EnsureSuccessStatusCode();
                var total = response.Content.Headers.ContentLength ?? 0;
                await using var source = await response.Content.ReadAsStreamAsync();
                await using var file = new FileStream(archive, FileMode.CreateNew, FileAccess.Write, FileShare.None);
                var buffer = new byte[81920];
                long получено = 0;
                var последний = -1;
                int прочитано;
                while ((прочитано = await source.ReadAsync(buffer, timeout.Token)) > 0)
                {
                    if (получено + прочитано > 64L * 1024 * 1024) throw new InvalidDataException("Слишком большой архив Node.js.");
                    await file.WriteAsync(buffer.AsMemory(0, прочитано));
                    получено += прочитано;
                    var процент = total > 0 ? (int)(получено * 100 / total) : -1;
                    if (процент != последний)
                    {
                        последний = процент;
                        BootStatus?.Invoke(total > 0
                            ? $"Устанавливаю Node.js — {получено / 1048576} МБ из {total / 1048576} МБ"
                            : $"Устанавливаю Node.js — {получено / 1048576} МБ");
                    }
                }
            }
            BootStatus?.Invoke("Распаковываю Node.js…");

            using var input = File.OpenRead(archive);
            if (Convert.ToHexString(await SHA256.HashDataAsync(input, timeout.Token)) != zipHash)
                throw new InvalidDataException("Не совпала контрольная сумма архива Node.js.");
            input.Position = 0;
            using var zip = new ZipArchive(input, ZipArchiveMode.Read);
            var entry = zip.GetEntry("node-v22.11.0-win-x64/node.exe") ?? throw new InvalidDataException("В архиве нет Node.js.");
            entry.ExtractToFile(unpacked);
            using var binary = File.OpenRead(unpacked);
            if (Convert.ToHexString(await SHA256.HashDataAsync(binary, timeout.Token)) != nodeHash)
                throw new InvalidDataException("Не совпала контрольная сумма Node.js.");
            if (!CanRunNode(unpacked) || !Layout.RestoreNode(unpacked)) return null;
            return ready;
        }
        catch (Exception error) { LogCrash(error); return null; }
        finally
        {
            try { File.Delete(archive); } catch { }
            try { File.Delete(unpacked); } catch { }
        }
    }

    // После обрыва установки node.exe может существовать, но не запускаться.
    // Версию проверяем до старта сервера, иначе на том же Node падал и откат.
    private static bool CanRunNode(string path)
    {
        if (!File.Exists(path)) return false;
        try
        {
            if (new FileInfo(path).Length == 0) return false;
            using var process = Process.Start(new ProcessStartInfo
            {
                FileName = path,
                Arguments = "--version",
                UseShellExecute = false,
                CreateNoWindow = true,
                RedirectStandardOutput = true,
                RedirectStandardError = true
            });
            if (process is null) return false;
            if (!process.WaitForExit(5000)) { process.Kill(true); return false; }
            var version = process.StandardOutput.ReadLine()?.Trim().TrimStart('v');
            return process.ExitCode == 0 && Version.TryParse(version, out var parsed) && parsed.Major >= 20;
        }
        catch { return false; }
    }

    private static string? FindNode()
    {
        if (CanRunNode(Layout.NodeExe)) return Layout.NodeExe;
        if (File.Exists(Layout.NodeExe)) Layout.Log("Node.js не запускается или устарел, ищу рабочую копию");
        if (CanRunNode(Layout.LegacyNodeExe))
            return Layout.RestoreNode(Layout.LegacyNodeExe) ? Layout.NodeExe : Layout.LegacyNodeExe;
        // В PATH могут быть несколько версий, в том числе устаревшие.
        foreach (var item in (Environment.GetEnvironmentVariable("PATH") ?? "").Split(Path.PathSeparator))
        {
            var folder = item.Trim().Trim('"');
            if (!Path.IsPathFullyQualified(folder)) continue;
            var candidate = Path.Combine(folder, "node.exe");
            if (CanRunNode(candidate)) return candidate;
        }
        return null;
    }

    private static async Task<string?> GetServerVersion()
    {
        try
        {
            using var timeout = new CancellationTokenSource(TimeSpan.FromMilliseconds(700));
            using var response = await LocalHttp.GetAsync($"{AppUrl}api/status?logs=0", timeout.Token);
            if (response.StatusCode != HttpStatusCode.OK) return null;
            using var document = JsonDocument.Parse(await response.Content.ReadAsStringAsync());
            if (!document.RootElement.TryGetProperty("appVersion", out var version)
                || version.ValueKind != JsonValueKind.String) return null;
            var value = version.GetString();
            return string.IsNullOrWhiteSpace(value) ? null : value;
        }
        catch { return null; }
    }

    // Идёт ли сейчас эфир в уже запущенной копии.
    internal static async Task<bool> IsBroadcasting() => (await ReadWindowState())?.Running == true;

    // Что делать с крестиком окна: идёт ли эфир и выбран ли трей. Настройка
    // живёт у сервера (config.closeToTray), поэтому берём её тем же запросом,
    // что и признак эфира. Сервер не ответил — null: тогда окно просто
    // закрывается, прятать в трей программу без сервера незачем.
    internal static async Task<(bool Running, bool CloseToTray)?> ReadWindowState()
    {
        try
        {
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(2));
            using var document = JsonDocument.Parse(await LocalHttp.GetStringAsync($"{AppUrl}api/status?logs=0", timeout.Token));
            var root = document.RootElement;
            var running = root.TryGetProperty("running", out var value) && value.ValueKind == JsonValueKind.True;
            var toTray = !(root.TryGetProperty("config", out var config)
                && config.TryGetProperty("closeToTray", out var tray) && tray.ValueKind == JsonValueKind.False);
            return (running, toTray);
        }
        catch { return null; }
    }

    internal static void StopBroadcast() => PostLocal("stop", TimeSpan.FromSeconds(5));

    private static void PostLocal(string action, TimeSpan limit)
    {
        try
        {
            using var timeout = new CancellationTokenSource(limit);
            using var content = new StringContent("{}", System.Text.Encoding.UTF8, "application/json");
            using var response = LocalHttp.PostAsync($"{AppUrl}api/{action}", content, timeout.Token).GetAwaiter().GetResult();
        }
        catch { }
    }

    // Готовность — это «сервер отвечает», а не «версии совпали». Строгое
    // сравнение однажды уже подвесило запуск на полторы минуты из-за расхождения
    // в один номер; своя версия проверяется там, где это правда важно —
    // при обнаружении чужого запущенного экземпляра.
    internal static async Task<bool> IsReady() => await GetServerVersion() is not null;

    // Ждём, пока сервер действительно закроется. Он в этот момент вежливо
    // останавливает захват: помощник успевает закрыть сессию Windows, и жёлтая
    // рамка вокруг захваченного окна снимается сразу, а не висит после выхода.
    internal static async Task WaitForServerExit(TimeSpan limit)
    {
        var предел = DateTime.UtcNow + limit;
        while (DateTime.UtcNow < предел)
        {
            if (await GetServerVersion() is null) return;
            await Task.Delay(120);
        }
    }

    internal static void ShutdownServer() => PostLocal("shutdown", TimeSpan.FromSeconds(2));

    internal static void ShutdownForSessionEnd() => PostLocal("shutdown", TimeSpan.FromMilliseconds(700));

    // Ошибка запуска: причина с кодом уходит в launcher.log, а окно предлагает скопировать
    // отчёт для помощи (сервер не поднялся — отчёт из интерфейса недоступен).
    internal static void ShowError(string message, string? code = null)
    {
        LauncherLog.Write("launcher.log", "error", "лаунчер", "STARTUP_ERROR", message, code);
        if (noWindow) { Environment.ExitCode = 1; return; }
        try
        {
            var answer = MessageBox.Show(
                message + Environment.NewLine + Environment.NewLine + (code is null ? "" : $"Код проблемы: {code}" + Environment.NewLine) +
                "Скопировать отчёт для помощи в буфер обмена?",
                "VRCast Bridge", MessageBoxButtons.YesNo, MessageBoxIcon.Error);
            if (answer == DialogResult.Yes) Clipboard.SetText(LauncherLog.BuildReport(message, code));
        }
        catch { }
    }
}

internal sealed class ChildProcessJob : IDisposable
{
    private IntPtr _handle;
    private IntPtr _port;
    private const uint JobObjectLimitKillOnJobClose = 0x00002000;
    private const int JobObjectAssociateCompletionPortInformation = 7;
    private const uint JobObjectMsgNewProcess = 6;

    private ChildProcessJob(Process process)
    {
        _handle = CreateJobObject(IntPtr.Zero, null);
        if (_handle == IntPtr.Zero) throw new InvalidOperationException("Windows не создала группу процессов.");
        var information = new JobObjectExtendedLimitInformation
        {
            BasicLimitInformation = new JobObjectBasicLimitInformation { LimitFlags = JobObjectLimitKillOnJobClose }
        };
        var size = Marshal.SizeOf<JobObjectExtendedLimitInformation>();
        var pointer = Marshal.AllocHGlobal(size);
        try
        {
            Marshal.StructureToPtr(information, pointer, false);
            if (!SetInformationJobObject(_handle, 9, pointer, (uint)size))
                throw new InvalidOperationException("Windows не смогла привязать процессы трансляции к приложению.");
            // Подписка на новые процессы — до привязки node, чтобы не пропустить
            // ни одного: всё, что он запустит, попадает в эту же группу.
            WatchNewProcesses();
            if (!AssignProcessToJobObject(_handle, process.Handle))
            {
                Dispose();
                throw new InvalidOperationException("Windows не смогла привязать процессы трансляции к приложению.");
            }
        }
        finally { Marshal.FreeHGlobal(pointer); }
        PowerThrottling.Disable(process.Id);
    }

    internal static ChildProcessJob Attach(Process process) => new(process);

    // Windows 11 (и 10 на батарее/сбалансированной схеме) переводит процессы,
    // которые «не видны пользователю», в режим экономии EcoQoS: пониженная
    // частота и энергоэффективные ядра. У node, ffmpeg и MediaMTX нет окон, а
    // окно программы часто свёрнуто — система легко считает эфир фоновым, и
    // кодировщик перестаёт успевать: фризы именно при свёрнутом окне. Node сам
    // отказаться от этого не может (в нём нет SetProcessInformation), поэтому
    // это делает оболочка: группа процессов сообщает в порт завершения о
    // каждом новом процессе, и он сразу получает отказ от троттлинга. Это
    // событие, а не опрос: поток спит на порту и не тратит ничего.
    private void WatchNewProcesses()
    {
        _port = CreateIoCompletionPort(new IntPtr(-1), IntPtr.Zero, UIntPtr.Zero, 1);
        if (_port == IntPtr.Zero) return;
        var link = new JobObjectAssociateCompletionPort { CompletionKey = IntPtr.Zero, CompletionPort = _port };
        var size = Marshal.SizeOf<JobObjectAssociateCompletionPort>();
        var pointer = Marshal.AllocHGlobal(size);
        try
        {
            Marshal.StructureToPtr(link, pointer, false);
            if (!SetInformationJobObject(_handle, JobObjectAssociateCompletionPortInformation, pointer, (uint)size))
            {
                CloseHandle(_port); _port = IntPtr.Zero; return;
            }
        }
        finally { Marshal.FreeHGlobal(pointer); }
        var port = _port;
        new Thread(() =>
        {
            // Закрытие порта в Dispose будит поток с ошибкой — на этом он выходит.
            while (GetQueuedCompletionStatus(port, out var message, out _, out var data, uint.MaxValue))
            {
                if (message == JobObjectMsgNewProcess) PowerThrottling.Disable((int)data.ToInt64());
            }
        }) { IsBackground = true, Name = "VRCast job watcher" }.Start();
    }

    public void Dispose()
    {
        if (_handle == IntPtr.Zero) return;
        CloseHandle(_handle);
        _handle = IntPtr.Zero;
        if (_port != IntPtr.Zero) { CloseHandle(_port); _port = IntPtr.Zero; }
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] private static extern IntPtr CreateJobObject(IntPtr attributes, string? name);
    [DllImport("kernel32.dll")] private static extern bool SetInformationJobObject(IntPtr job, int informationClass, IntPtr information, uint length);
    [DllImport("kernel32.dll")] private static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")] private static extern IntPtr CreateIoCompletionPort(IntPtr file, IntPtr existingPort, UIntPtr key, uint threads);
    [DllImport("kernel32.dll")] private static extern bool GetQueuedCompletionStatus(IntPtr port, out uint bytes, out UIntPtr key, out IntPtr overlapped, uint milliseconds);

    [StructLayout(LayoutKind.Sequential)] private struct JobObjectAssociateCompletionPort
    {
        public IntPtr CompletionKey, CompletionPort;
    }

    [StructLayout(LayoutKind.Sequential)] private struct IoCounters
    {
        public ulong ReadOperationCount, WriteOperationCount, OtherOperationCount, ReadTransferCount, WriteTransferCount, OtherTransferCount;
    }
    [StructLayout(LayoutKind.Sequential)] private struct JobObjectBasicLimitInformation
    {
        public long PerProcessUserTimeLimit, PerJobUserTimeLimit;
        public uint LimitFlags;
        public UIntPtr MinimumWorkingSetSize, MaximumWorkingSetSize;
        public uint ActiveProcessLimit;
        public UIntPtr Affinity;
        public uint PriorityClass, SchedulingClass;
    }
    [StructLayout(LayoutKind.Sequential)] private struct JobObjectExtendedLimitInformation
    {
        public JobObjectBasicLimitInformation BasicLimitInformation;
        public IoCounters IoInfo;
        public UIntPtr ProcessMemoryLimit, JobMemoryLimit, PeakProcessMemoryUsed, PeakJobMemoryUsed;
    }
}

// Отказ процесса от энергосберегающего троттлинга (EcoQoS). Флаг «управляю
// скоростью выполнения» с нулевым состоянием значит «никогда не замедлять»,
// даже когда система считает процесс фоновым. Второй флаг просит Windows 11
// не игнорировать запросы точного таймера (ffmpeg держит темп -re по нему),
// пока окна не видно. Windows 10 второй флаг не знает и отвечает ошибкой —
// тогда повторяем с одним первым. Где нет и первого (до 1709) — молча ничего.
internal static class PowerThrottling
{
    private const uint ProcessSetInformation = 0x0200;
    private const int ProcessPowerThrottlingClass = 4;
    private const uint ExecutionSpeed = 0x1;
    private const uint IgnoreTimerResolution = 0x4;

    internal static void Disable(int processId)
    {
        var process = OpenProcess(ProcessSetInformation, false, processId);
        if (process == IntPtr.Zero) return;
        try
        {
            var state = new State { Version = 1, ControlMask = ExecutionSpeed | IgnoreTimerResolution, StateMask = 0 };
            if (!SetProcessInformation(process, ProcessPowerThrottlingClass, ref state, (uint)Marshal.SizeOf<State>()))
            {
                state.ControlMask = ExecutionSpeed;
                SetProcessInformation(process, ProcessPowerThrottlingClass, ref state, (uint)Marshal.SizeOf<State>());
            }
        }
        finally { CloseHandle(process); }
    }

    [StructLayout(LayoutKind.Sequential)] private struct State
    {
        public uint Version, ControlMask, StateMask;
    }

    [DllImport("kernel32.dll")] private static extern IntPtr OpenProcess(uint access, bool inherit, int processId);
    [DllImport("kernel32.dll")] private static extern bool SetProcessInformation(IntPtr process, int informationClass, ref State information, uint size);
    [DllImport("kernel32.dll")] private static extern bool CloseHandle(IntPtr handle);
}

// Установщик: куда положить программу и делать ли ярлык.
internal sealed class SetupWindow : Form
{
    private readonly TextBox _folder = new() { Left = 20, Top = 76, Width = 380, Height = 26 };
    private readonly Button _browse = new() { Left = 408, Top = 75, Width = 92, Height = 28, Text = "Обзор…" };
    private readonly CheckBox _desktop = new() { Left = 20, Top = 118, Width = 480, Text = "Создать ярлык на рабочем столе", Checked = true };
    private readonly CheckBox _menu = new() { Left = 20, Top = 144, Width = 480, Text = "Добавить в меню «Пуск»", Checked = true };
    private readonly Button _install = new() { Left = 380, Top = 216, Width = 120, Height = 34, Text = "Установить" };
    private readonly Label _status = new() { Left = 20, Top = 186, Width = 480, Height = 20, Text = "Программа займёт около 60 МБ." };
    private readonly ProgressBar _bar = new() { Left = 20, Top = 208, Width = 340, Height = 12, Visible = false };

    internal SetupWindow()
    {
        Text = "Установка VRCast Bridge";
        FormBorderStyle = FormBorderStyle.FixedDialog;
        MaximizeBox = false;
        StartPosition = FormStartPosition.CenterScreen;
        ClientSize = new Size(520, 270);
        BackColor = Color.FromArgb(14, 12, 24);
        ForeColor = Color.FromArgb(244, 241, 255);
        Font = new Font("Segoe UI", 9F);
        Icon = MainWindow.LoadAppIcon();

        Controls.Add(new Label { Left = 20, Top = 20, Width = 480, Height = 24, Font = new Font("Segoe UI", 12F, FontStyle.Bold), Text = "VRCast Bridge" });
        Controls.Add(new Label { Left = 20, Top = 50, Width = 480, Text = "Куда установить:" });
        var уже = Program.KnownInstallFolder();
        _folder.Text = уже ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "Programs", "VRCast Bridge");
        if (уже is not null)
        {
            Text = "Обновление VRCast Bridge";
            _install.Text = "Обновить";
            _status.Text = "Программа уже установлена — обновлю её на месте.";
        }
        Controls.AddRange(new Control[] { _folder, _browse, _desktop, _menu, _status, _bar, _install });

        _browse.Click += (_, _) =>
        {
            using var dialog = new FolderBrowserDialog { SelectedPath = _folder.Text };
            if (dialog.ShowDialog(this) == DialogResult.OK) _folder.Text = Path.Combine(dialog.SelectedPath, "VRCast Bridge");
        };
        AcceptButton = _install;
        _install.Click += async (_, _) => await InstallAsync();
    }

    private async Task InstallAsync()
    {
        _install.Enabled = false; _browse.Enabled = false; _folder.Enabled = false;
        // Полоса показывает настоящие проценты. Бегущая полоска не доходила до
        // конца никогда, окно закрывалось само — и выглядело это как обрыв.
        _bar.Visible = true; _bar.Style = ProgressBarStyle.Continuous; _bar.Maximum = 100; _bar.Value = 0;
        try
        {
            var target = _folder.Text.Trim();
            Directory.CreateDirectory(target);
            var source = Environment.ProcessPath ?? Application.ExecutablePath;
            var destination = Path.Combine(target, "VRCast Bridge.exe");
            if (!string.Equals(source, destination, StringComparison.OrdinalIgnoreCase))
            {
                var всего = new FileInfo(source).Length;
                var всегоМб = всего / 1048576;
                await using var чтение = File.OpenRead(source);
                await using var запись = File.Create(destination);
                var буфер = new byte[1 << 20];
                long скопировано = 0;
                int прочитано;
                while ((прочитано = await чтение.ReadAsync(буфер)) > 0)
                {
                    await запись.WriteAsync(буфер.AsMemory(0, прочитано));
                    скопировано += прочитано;
                    var процент = всего > 0 ? (int)(скопировано * 100 / всего) : 100;
                    _bar.Value = Math.Clamp(процент, 0, 100);
                    _status.Text = $"Копирую программу — {скопировано / 1048576} МБ из {всегоМб} МБ";
                    Application.DoEvents();
                }
            }
            _bar.Value = 100;
            await File.WriteAllTextAsync(Path.Combine(target, Program.InstalledMarker), DateTime.Now.ToString("s"));
            Program.RememberInstallFolder(target);

            _status.Text = "Создаю ярлыки…";
            if (_desktop.Checked) MakeShortcut(destination, Environment.SpecialFolder.DesktopDirectory);
            if (_menu.Checked) MakeShortcut(destination, Environment.SpecialFolder.Programs);

            _status.Text = "Готово. Запускаю программу…";
            Process.Start(new ProcessStartInfo(destination) { WorkingDirectory = target, UseShellExecute = true });
            await Task.Delay(1200);
            Close();
        }
        catch (Exception error)
        {
            _bar.Visible = false;
            _status.Text = $"Не удалось установить: {error.Message}";
            _install.Enabled = true; _browse.Enabled = true; _folder.Enabled = true;
        }
    }

    // Оболочка Windows доступна и в чистой системе без рабочего PowerShell.
    [ComImport, Guid("00021401-0000-0000-C000-000000000046")]
    private class ShellLink { }

    // Порядок методов соответствует таблице IShellLinkW вплоть до SetPath.
    [ComImport, Guid("000214F9-0000-0000-C000-000000000046"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
    private interface IShellLinkW
    {
        void GetPath(nint path, int length, nint findData, uint flags);
        void GetIDList(out nint idList);
        void SetIDList(nint idList);
        void GetDescription(nint text, int length);
        void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string text);
        void GetWorkingDirectory(nint directory, int length);
        void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string directory);
        void GetArguments(nint arguments, int length);
        void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string arguments);
        void GetHotkey(out ushort hotkey);
        void SetHotkey(ushort hotkey);
        void GetShowCmd(out int command);
        void SetShowCmd(int command);
        void GetIconLocation(nint path, int length, out int index);
        void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string path, int index);
        void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string path, uint reserved);
        void Resolve(nint window, uint flags);
        void SetPath([MarshalAs(UnmanagedType.LPWStr)] string path);
    }

    internal static void MakeShortcut(string target, Environment.SpecialFolder folder)
    {
        try
        {
            var directory = Environment.GetFolderPath(folder, Environment.SpecialFolderOption.Create);
            if (!Path.IsPathFullyQualified(directory)) throw new DirectoryNotFoundException();
            var path = Path.GetFullPath(target);
            var link = (IShellLinkW)new ShellLink();
            link.SetPath(path);
            link.SetWorkingDirectory(Path.GetDirectoryName(path)!);
            var file = (System.Runtime.InteropServices.ComTypes.IPersistFile)link;
            file.Save(Path.Combine(directory, "VRCast Bridge.lnk"), true);
        }
        catch (Exception error)
        {
            LauncherLog.Write("launcher.log", "warn", "установка", "SHORTCUT_FAILED",
                $"Не удалось создать ярлык ({folder}, 0x{error.HResult:X8})");
        }
    }
}

internal sealed class MainWindow : Form
{
    private readonly WebView2 _webView = new() { Dock = DockStyle.Fill };
    private bool _closing;
    private bool _ready;
    // Значок у часов: через него окно возвращается, когда крестик спрятал
    // программу в трей, а эфир при этом продолжает идти.
    private readonly NotifyIcon _tray = new() { Text = "VRCast Bridge" };
    private readonly ToolStripMenuItem _trayStop = new("Остановить эфир");
    private bool _exitRequested;
    private bool _trayHintShown;

    // Без явной иконки WinForms подставляет свою стандартную заглушку — именно
    // она и висела на панели задач вместо логотипа приложения.
    internal static Icon? LoadAppIcon()
    {
        try
        {
            using var stream = typeof(Program).Assembly.GetManifestResourceStream("VRCast.Payload.icon.ico");
            return stream is null ? null : new Icon(stream);
        }
        catch { return null; }
    }

    private readonly Task<Process?>? _serverTask;
    private ChildProcessJob? _job;

    internal MainWindow(Task<Process?> serverTask) : this()
    {
        _serverTask = serverTask;
    }

    private MainWindow()
    {
        Text = "VRCast Bridge";
        Icon = LoadAppIcon();
        Width = 1180;
        Height = 760;
        MinimumSize = new Size(980, 640);
        StartPosition = FormStartPosition.CenterScreen;

        BackColor = Color.FromArgb(14, 12, 24);
        AllowDrop = true;
        _webView.AllowExternalDrop = false;
        Controls.Add(_webView);
        Shown += InitializeWebView;
        // Что происходит на подготовке — видно прямо в окне.
        Program.BootStatus = message => { try { BeginInvoke(() => { if (_webView.CoreWebView2 is not null && !_ready) ShowSplash(message); }); } catch { } };
        // Свёрнутое или спрятанное в трей окно не должно декодировать эфир:
        // страница гасит предпросмотр и реже спрашивает сервер.
        Resize += (_, _) => SendVisibility();
        VisibleChanged += (_, _) => SendVisibility();
        SetupTray();
        // Геометрию применяем после создания окна: до этого WinForms пересчитывает
        // координаты под DPI другого монитора и окно уползает при каждом запуске.
        Shown += (_, _) => RestoreGeometry();
        // Окно не в фокусе — предпросмотр в нём не нужен (см. previewAllowed).
        Activated += (_, _) => SendPageEvent("vrcast-focus");
        Deactivate += (_, _) => SendPageEvent("vrcast-blur");
        FormClosing += OnClosing;
        DragEnter += (_, args) => { if (args.Data?.GetDataPresent(DataFormats.FileDrop) == true) args.Effect = DragDropEffects.Copy; };
        DragDrop += async (_, args) =>
        {
            if (args.Data?.GetData(DataFormats.FileDrop) is string[] paths) await AddMediaFiles(paths);
        };
        _webView.DragEnter += (_, args) => { if (args.Data?.GetDataPresent(DataFormats.FileDrop) == true) args.Effect = DragDropEffects.Copy; };
        _webView.DragDrop += async (_, args) =>
        {
            if (args.Data?.GetData(DataFormats.FileDrop) is string[] paths) await AddMediaFiles(paths);
        };
    }

    private void SendVisibility() =>
        SendPageEvent(!Visible || WindowState == FormWindowState.Minimized ? "vrcast-hidden" : "vrcast-shown");

    private void SendPageEvent(string name)
    {
        try { _webView.CoreWebView2?.ExecuteScriptAsync($"document.dispatchEvent(new Event('{name}'))"); } catch { }
    }

    private void SetupTray()
    {
        _tray.Icon = LoadAppIcon() ?? SystemIcons.Application;
        var menu = new ContextMenuStrip();
        var open = new ToolStripMenuItem("Открыть", null, (_, _) => ShowFromTray());
        open.Font = new Font(open.Font, FontStyle.Bold);
        _trayStop.Click += (_, _) => Task.Run(Program.StopBroadcast);
        menu.Items.Add(open);
        menu.Items.Add(_trayStop);
        menu.Items.Add(new ToolStripSeparator());
        menu.Items.Add(new ToolStripMenuItem("Выйти", null, (_, _) => ExitFromTray()));
        // «Остановить эфир» доступна, только когда эфир есть. Узнаём в фоне:
        // меню открывается сразу, пункт обновится через доли секунды.
        menu.Opening += (_, _) =>
        {
            _ = Task.Run(async () =>
            {
                var state = await Program.ReadWindowState();
                try { BeginInvoke(() => _trayStop.Enabled = state?.Running == true); } catch { }
            });
        };
        _tray.ContextMenuStrip = menu;
        _tray.MouseDoubleClick += (_, args) => { if (args.Button == MouseButtons.Left) ShowFromTray(); };
        _tray.Visible = true;
        FormClosed += (_, _) => { _tray.Visible = false; _tray.Dispose(); };
    }

    private void HideToTray()
    {
        Hide();
        if (_trayHintShown) return;
        _trayHintShown = true;
        _tray.ShowBalloonTip(4000, "VRCast Bridge работает в трее",
            "Эфир продолжается. Открыть окно — двойной щелчок по значку.", ToolTipIcon.None);
    }

    private void ShowFromTray()
    {
        if (_closing) return;
        Show();
        if (WindowState == FormWindowState.Minimized) WindowState = FormWindowState.Normal;
        Activate();
        BringToFront();
    }

    // «Выйти» из трея делает то же, что раньше делал крестик: спрашивает про
    // идущий эфир и штатно гасит сервер.
    private void ExitFromTray()
    {
        _exitRequested = true;
        Close();
    }

    protected override void WndProc(ref Message message)
    {
        if (Program.ShowWindowMessage != 0 && message.Msg == (int)Program.ShowWindowMessage)
        {
            ShowFromTray();
            return;
        }
        base.WndProc(ref message);
    }

    // Окно программы рисует WebView2. Если рантайма нет, раньше показывалась
    // ошибка и программа закрывалась — теперь ставим его сами, как и остальные
    // зависимости.
    private static async Task<bool> EnsureWebView2()
    {
        try { CoreWebView2Environment.GetAvailableBrowserVersionString(); return true; }
        catch { }
        var setup = Path.Combine(Program.DataDir, Path.GetRandomFileName() + ".exe");
        try
        {
            using var timeout = new CancellationTokenSource(TimeSpan.FromMinutes(10));
            using (var http = new HttpClient { Timeout = TimeSpan.FromMinutes(10) })
            await using (var source = await http.GetStreamAsync("https://go.microsoft.com/fwlink/p/?LinkId=2124703", timeout.Token))
            await using (var file = new FileStream(setup, FileMode.CreateNew, FileAccess.Write, FileShare.None))
                await source.CopyToAsync(file, timeout.Token);
            using var verified = ExecutableTrust.Open(setup, microsoft: true);
            using var installer = Process.Start(new ProcessStartInfo
            {
                FileName = setup,
                Arguments = "/silent /install",
                UseShellExecute = false,
                CreateNoWindow = true
            });
            if (installer is not null) await installer.WaitForExitAsync();
            CoreWebView2Environment.GetAvailableBrowserVersionString();
            return true;
        }
        catch (Exception error) { Program.LogCrash(error); return false; }
        finally { try { File.Delete(setup); } catch { } }
    }

    private async void InitializeWebView(object? sender, EventArgs eventArgs)
    {
        try
        {
            if (!await EnsureWebView2())
            {
                Program.ShowError("Не удалось установить Microsoft Edge WebView2 Runtime.\nПроверьте интернет и запустите программу снова.");
                Close();
                return;
            }
            var userData = Path.Combine(Program.DataDir, "WebView2");
            var environment = await CoreWebView2Environment.CreateAsync(userDataFolder: userData);
            await _webView.EnsureCoreWebView2Async(environment);
            _webView.CoreWebView2.Settings.AreDevToolsEnabled = false;
            _webView.CoreWebView2.Settings.AreBrowserAcceleratorKeysEnabled = true;
            _webView.CoreWebView2.NewWindowRequested += (_, args) =>
            {
                args.Handled = true;
                if (Uri.TryCreate(args.Uri, UriKind.Absolute, out var uri) && uri.Scheme is "http" or "https")
                    Process.Start(new ProcessStartInfo(uri.AbsoluteUri) { UseShellExecute = true });
            };
            _webView.CoreWebView2.NavigationStarting += (_, args) =>
            {
                if (args.Uri.StartsWith("vrcast://select-region", StringComparison.OrdinalIgnoreCase))
                {
                    args.Cancel = true;
                    BeginInvoke(SelectRegion);
                    return;
                }
                if (args.Uri.StartsWith("vrcast://pick-media", StringComparison.OrdinalIgnoreCase))
                {
                    args.Cancel = true;
                    BeginInvoke(PickMediaFiles);
                    return;
                }
                if (args.Uri.StartsWith("vrcast://highlight", StringComparison.OrdinalIgnoreCase))
                {
                    args.Cancel = true;
                    BeginInvoke(() => HighlightSource(args.Uri));
                    return;
                }
                if (args.Uri.StartsWith("vrcast://open-folder", StringComparison.OrdinalIgnoreCase))
                {
                    args.Cancel = true;
                    var folder = Program.DataDir;
                    BeginInvoke(() =>
                    {
                        try { Process.Start(new ProcessStartInfo(LauncherLog.Dir) { UseShellExecute = true }); } catch { }
                    });
                    return;
                }
                if (args.Uri.StartsWith("vrcast://close", StringComparison.OrdinalIgnoreCase))
                {
                    args.Cancel = true;
                    BeginInvoke(Close);
                    return;
                }
                if (args.Uri.StartsWith("vrcast://apply-update", StringComparison.OrdinalIgnoreCase))
                {
                    args.Cancel = true;
                    BeginInvoke(ApplyUpdateSwap);
                }
            };
            // На первом запуске программа докачивает Node и кодировщик — это минуты.
            // Раньше окно сразу шло на адрес сервера и показывало «не удалось открыть
            // страницу». Теперь показываем заставку и повторяем, пока сервер не ответит.
            if (await Program.IsReady())
            {
                _ = AttachServerJob();
                _ready = true;
                _webView.CoreWebView2.Navigate(Program.AppUrl);
            }
            else
            {
                ShowSplash();
                _ = WaitForServerAsync();
            }
        }
        catch (Exception error)
        {
            Program.ShowError($"Не удалось открыть окно программы:\n{error.Message}\n\nУбедитесь, что Microsoft Edge WebView2 Runtime установлен.");
            Close();
        }
    }

    // Ждём готовности сервера в фоне и открываем окно ровно один раз.
    // Привязка сервера к группе процессов приложения. Раньше она делалась
    // только в WaitForServerAsync, а на втором запуске сервер обычно успевает
    // подняться раньше окна и туда не попадает: снятие «VRCast Bridge.exe»
    // через диспетчер задач оставляло жить node, ffmpeg, mediamtx и захват
    // окна — вместе с жёлтой рамкой на чужом окне.
    private async Task AttachServerJob()
    {
        // Обычно сервер уже в группе — её привязывают сразу при запуске node.
        // Этот путь остаётся страховкой на случай, если ранняя привязка не
        // удалась (процесс мог быть уже в чужой группе).
        if (_job is not null || Program.ServerJob is not null || _serverTask is null) return;
        try
        {
            var процесс = await _serverTask;
            if (процесс is not null) _job = ChildProcessJob.Attach(процесс);
        }
        catch { }
    }

    private async Task WaitForServerAsync()
    {
        for (var attempt = 0; attempt < 900 && !_closing; attempt++)
        {
            if (await Program.IsReady())
            {
                await AttachServerJob();
                if (!_closing) BeginInvoke(() => { _ready = true; _webView.CoreWebView2?.Navigate(Program.AppUrl); });
                return;
            }
            // Подготовка закончилась, а сервер не отвечает — показываем причину,
            // а не бесконечную заставку.
            if (_serverTask is { IsCompleted: true })
            {
                var процесс = _serverTask.IsCompletedSuccessfully ? _serverTask.Result : null;
                var died = процесс is null || процесс.HasExited;
                if (died && !await Program.IsReady())
                {
                    if (!_closing) BeginInvoke(() => ShowFailure());
                    return;
                }
            }
            await Task.Delay(300);
        }
        if (!_closing) BeginInvoke(() => ShowFailure());
    }

    // Самообновление без посредников. Раньше подмену делал cmd-скрипт, запущенный
    // через PowerShell и WMI; на части компьютеров (правило антивируса против
    // запуска процессов через WMI, сломанный PowerShell) он не стартовал, сервер
    // уже был закрыт — и окно навсегда застывало на «100%». Запущенный exe нельзя
    // перезаписать, но можно переименовать: уводим себя в .old, кладём новую
    // версию на своё место, запускаем её и выходим. Новая удалит .old сама.
    private bool _updating;
    private async void ApplyUpdateSwap()
    {
        if (_updating) return;
        var target = Environment.ProcessPath;
        var update = Path.Combine(Program.DataDir, "update", "VRCast Bridge.exe");
        if (string.IsNullOrEmpty(target) || !File.Exists(update)) return;
        _updating = true;
        var stopped = false;
        void StartUpdated()
        {
            using var child = Process.Start(new ProcessStartInfo(target, "--after-update") { UseShellExecute = false })
                ?? throw new InvalidOperationException("Не удалось запустить программу.");
        }
        try
        {
            await UpdateSwap.Apply(update, target, async () =>
            {
                // Штатное завершение возвращает звук и останавливает захват.
                await Task.Run(Program.ShutdownServer);
                await Program.WaitForServerExit(TimeSpan.FromSeconds(6));
                stopped = true;
            }, StartUpdated);
        }
        catch (Exception error)
        {
            MessageBox.Show(this, $"Не удалось установить обновление:\n{error.Message}\n\nСкачайте новую версию со страницы релизов на GitHub.",
                "VRCast Bridge", MessageBoxButtons.OK, MessageBoxIcon.Warning);
            // Повторная попытка при неудачном откате затрёт резервный .old.
            if (error is UpdateSwap.RestoreFailed) return;
            if (!stopped) { _updating = false; return; }
            // Старая версия тоже ждёт освобождения mutex через --after-update.
            try { StartUpdated(); }
            catch (Exception restart)
            {
                MessageBox.Show(this, $"Запустите VRCast Bridge вручную.\n{restart.Message}",
                    "VRCast Bridge", MessageBoxButtons.OK, MessageBoxIcon.Warning);
                return;
            }
        }
        Environment.Exit(0);
    }

    private void ShowFailure()
    {
        var tail = string.Empty;
        try
        {
            tail = LauncherLog.Tail("launcher.log", 8);
        }
        catch { }
        var текст = System.Net.WebUtility.HtmlEncode(tail.Length > 0 ? tail : "Журнал пуст.");
        try
        {
            _webView.CoreWebView2?.NavigateToString(
                "<!doctype html><meta charset=\"utf-8\">" +
                "<style>html,body{height:100%;margin:0;background:#0e0c18;color:#f4f1ff;" +
                "font:14px 'Segoe UI',system-ui,sans-serif;display:grid;place-items:center}" +
                "div{max-width:560px;display:grid;gap:12px}pre{max-height:220px;overflow:auto;padding:10px;" +
                "background:#16132a;border:1px solid #332d55;border-radius:8px;color:#a8a0cc;font-size:12px;white-space:pre-wrap}" +
                "b{font-size:16px}</style><div><b>Сервер не запустился</b>" +
                "<span>Проверьте интернет: при первом запуске догружаются компоненты. Ниже — что записал журнал.</span>" +
                "<pre>" + текст + "</pre></div>");
        }
        catch { }
    }

    private void ShowSplash(string message = "Подготовка к запуску")
    {
        try
        {
            _webView.CoreWebView2?.NavigateToString(
                "<!doctype html><meta charset=\"utf-8\">" +
                "<style>html,body{height:100%;margin:0;display:grid;place-items:center;background:#0e0c18;" +
                "color:#a8a0cc;font:14px 'Segoe UI',system-ui,sans-serif}" +
                "div{display:grid;gap:10px;justify-items:center}" +
                "b{color:#f4f1ff;font-size:15px;font-weight:600}" +
                "i{width:26px;height:26px;border:2px solid #332d55;border-top-color:#8f6bff;border-radius:50%;" +
                "animation:spin 1s linear infinite}" +
                "@keyframes spin{to{transform:rotate(360deg)}}</style>" +
                "<div><i></i><b>VRCast Bridge готовится к работе</b>" +
                "<span>" + System.Net.WebUtility.HtmlEncode(message) + "</span></div>");
        }
        catch { }
    }

    private async void PickMediaFiles()
    {
        using var dialog = new OpenFileDialog
        {
            Multiselect = true,
            Title = "Добавить в медиа-очередь",
            Filter = "Видео и аудио|*.mp4;*.mkv;*.webm;*.mov;*.avi;*.m4v;*.mp3;*.m4a;*.aac;*.flac;*.wav;*.ogg;*.opus|Все файлы|*.*"
        };
        if (dialog.ShowDialog(this) == DialogResult.OK) await AddMediaFiles(dialog.FileNames);
    }

    private async Task AddMediaFiles(string[] paths)
    {
        var json = JsonSerializer.Serialize(paths);
        await _webView.ExecuteScriptAsync($"window.addLocalFiles({json})");
    }

    private async void SelectRegion()
    {
        Hide();
        await Task.Delay(180);
        using var selector = new RegionSelector();
        var result = selector.ShowDialog();
        Show();
        Activate();
        if (result != DialogResult.OK || selector.SelectedRegion.Width < 64 || selector.SelectedRegion.Height < 64) return;
        var region = selector.SelectedRegion;
        await _webView.ExecuteScriptAsync($"window.applySelectedRegion({{x:{region.X},y:{region.Y},width:{region.Width},height:{region.Height}}})");
    }

    private void HighlightSource(string uriText)
    {
        try
        {
            var uri = new Uri(uriText);
            var values = uri.Query.TrimStart('?').Split('&', StringSplitOptions.RemoveEmptyEntries)
                .Select(part => part.Split('=', 2))
                .Where(part => part.Length == 2)
                .ToDictionary(part => part[0], part => int.Parse(Uri.UnescapeDataString(part[1])));
            var rectangle = new Rectangle(values["x"], values["y"], values["width"], values["height"]);
            if (rectangle.Width < 32 || rectangle.Height < 32) return;
            var outline = new CaptureOutline(rectangle);
            outline.Show();
        }
        catch { }
    }

    // Размер и положение окна помнятся между запусками.
    private static string GeometryPath => Path.Combine(
        Program.DataDir, "window.txt");

    private void RestoreGeometry()
    {
        try
        {
            var parts = File.ReadAllText(GeometryPath).Split(',');
            if (parts.Length != 5) return;
            var saved = new Rectangle(int.Parse(parts[0]), int.Parse(parts[1]), int.Parse(parts[2]), int.Parse(parts[3]));
            if (saved.Width < MinimumSize.Width || saved.Height < MinimumSize.Height) return;
            // Монитор могли отключить — окно не должно уехать за пределы рабочего стола.
            if (!Screen.AllScreens.Any(screen => screen.WorkingArea.IntersectsWith(saved))) return;
            StartPosition = FormStartPosition.Manual;
            Bounds = saved;
            if (parts[4] == "1") WindowState = FormWindowState.Maximized;
        }
        catch { }
    }

    private void SaveGeometry()
    {
        try
        {
            var bounds = WindowState == FormWindowState.Normal ? Bounds : RestoreBounds;
            var maximized = WindowState == FormWindowState.Maximized ? 1 : 0;
            Directory.CreateDirectory(Path.GetDirectoryName(GeometryPath)!);
            File.WriteAllText(GeometryPath, $"{bounds.X},{bounds.Y},{bounds.Width},{bounds.Height},{maximized}");
        }
        catch { }
    }

    private void OnClosing(object? sender, FormClosingEventArgs eventArgs)
    {
        if (_closing) return;
        // Завершение сеанса нельзя отменять ради трея или вопроса об эфире.
        if (eventArgs.CloseReason != CloseReason.UserClosing)
        {
            _closing = true;
            _tray.Visible = false;
            SaveGeometry();
            Program.ShutdownForSessionEnd();
            return;
        }
        // Task.Run обязателен: прямое ожидание на потоке окна встанет намертво.
        (bool Running, bool CloseToTray)? состояние = null;
        try
        {
            var запрос = Task.Run(Program.ReadWindowState);
            if (запрос.Wait(TimeSpan.FromSeconds(2.5))) состояние = запрос.Result;
        }
        catch { }
        // Крестик при выбранном трее только прячет окно: сервер и эфир живут.
        // Выход из трея, выключение Windows и снятие задачи — настоящий выход.
        if (!_exitRequested && состояние?.CloseToTray == true)
        {
            eventArgs.Cancel = true;
            HideToTray();
            return;
        }
        _exitRequested = false;
        // Эфир идёт прямо сейчас — закрытие оборвёт его у всех, кто смотрит.
        // Спрашиваем, как спрашивает любой редактор про несохранённый файл.
        // Окно может быть спрятано в трее — тогда вопрос без владельца, иначе
        // он открылся бы за другими окнами.
        var вЭфире = состояние?.Running == true;
        if (вЭфире && MessageBox.Show(Visible ? this : null,
                "Сейчас идёт эфир — если закрыть программу, у зрителей он прервётся."
                + Environment.NewLine + Environment.NewLine + "Всё равно закрыть?",
                "VRCast Bridge", MessageBoxButtons.YesNo, MessageBoxIcon.Warning, MessageBoxDefaultButton.Button2) != DialogResult.Yes)
        {
            eventArgs.Cancel = true;
            return;
        }
        _closing = true;
        _tray.Visible = false;
        SaveGeometry();
        // Окно убираем сразу, а процесс живёт ещё пару секунд: за это время
        // сервер штатно сворачивает захват. Раньше всё убивалось разом, и
        // подсветка захваченного окна оставалась висеть.
        eventArgs.Cancel = true;
        Hide();
        Task.Run(async () =>
        {
            Program.ShutdownServer();
            await Program.WaitForServerExit(TimeSpan.FromSeconds(4));
            try { BeginInvoke(Close); } catch { Environment.Exit(0); }
        });
    }
}

internal sealed class RegionSelector : Form
{
    private Point _start;
    private Rectangle _selection;
    private bool _dragging;

    internal Rectangle SelectedRegion => new(_selection.X + Bounds.X, _selection.Y + Bounds.Y, _selection.Width, _selection.Height);

    internal RegionSelector()
    {
        FormBorderStyle = FormBorderStyle.None;
        StartPosition = FormStartPosition.Manual;
        Bounds = SystemInformation.VirtualScreen;
        TopMost = true;
        ShowInTaskbar = false;
        BackColor = Color.Black;
        Opacity = 0.35;
        Cursor = Cursors.Cross;
        DoubleBuffered = true;
        KeyPreview = true;
        MouseDown += (_, args) =>
        {
            if (args.Button != MouseButtons.Left) return;
            _start = args.Location;
            _selection = Rectangle.Empty;
            _dragging = true;
        };
        MouseMove += (_, args) =>
        {
            if (!_dragging) return;
            _selection = Normalize(_start, args.Location);
            Invalidate();
        };
        MouseUp += (_, args) =>
        {
            if (!_dragging || args.Button != MouseButtons.Left) return;
            _dragging = false;
            _selection = Normalize(_start, args.Location);
            DialogResult = _selection.Width >= 64 && _selection.Height >= 64 ? DialogResult.OK : DialogResult.Cancel;
            Close();
        };
        KeyDown += (_, args) =>
        {
            if (args.KeyCode != Keys.Escape) return;
            DialogResult = DialogResult.Cancel;
            Close();
        };
    }

    protected override void OnPaint(PaintEventArgs args)
    {
        base.OnPaint(args);
        if (_selection.IsEmpty) return;
        using var fill = new SolidBrush(Color.FromArgb(90, 143, 107, 255));
        using var pen = new Pen(Color.FromArgb(143, 107, 255), 4);
        args.Graphics.FillRectangle(fill, _selection);
        args.Graphics.DrawRectangle(pen, _selection);
    }

    private static Rectangle Normalize(Point start, Point end) => new(
        Math.Min(start.X, end.X), Math.Min(start.Y, end.Y),
        Math.Abs(end.X - start.X), Math.Abs(end.Y - start.Y));
}

internal sealed class CaptureOutline : Form
{
    private readonly System.Windows.Forms.Timer _timer = new() { Interval = 2200 };
    private static readonly IntPtr HwndTopMost = new(-1);
    private const uint WdaExcludeFromCapture = 0x00000011;
    private const uint SwpNoActivate = 0x0010;
    private const uint SwpNoMove = 0x0002;
    private const uint SwpNoSize = 0x0001;

    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern bool SetWindowDisplayAffinity(IntPtr window, uint affinity);
    [System.Runtime.InteropServices.DllImport("user32.dll")]
    private static extern bool SetWindowPos(IntPtr window, IntPtr insertAfter, int x, int y, int width, int height, uint flags);

    protected override bool ShowWithoutActivation => true;

    private readonly Rectangle _target;

    internal CaptureOutline(Rectangle rectangle)
    {
        // Рамку кладём ВНУТРЬ окна: снаружи её не видно у окна на весь экран.
        _target = rectangle;
        FormBorderStyle = FormBorderStyle.None;
        StartPosition = FormStartPosition.Manual;
        TopMost = true;
        ShowInTaskbar = false;
        BackColor = Color.Magenta;
        TransparencyKey = Color.Magenta;
        DoubleBuffered = true;
        _timer.Tick += (_, _) => Close();
        Shown += (_, _) =>
        {
            SetWindowDisplayAffinity(Handle, WdaExcludeFromCapture);
            // Координаты ставим уже созданному окну: WinForms пересчитывает
            // Bounds под масштаб экрана, и рамка уезжала мимо цели.
            SetWindowPos(Handle, HwndTopMost, _target.X, _target.Y, _target.Width, _target.Height, SwpNoActivate);
            _timer.Start();
        };
        FormClosed += (_, _) => _timer.Dispose();
    }

    protected override void OnPaint(PaintEventArgs args)
    {
        base.OnPaint(args);
        // Рамка тонкая и прижата к самому краю окна: толстая перекрывала
        // содержимое у окон во весь экран. Тёмная подложка под ней даёт
        // контраст и на светлом кадре, и на тёмном.
        using var shadow = new Pen(Color.FromArgb(200, 10, 12, 20), 3);
        using var edge = new Pen(Color.FromArgb(240, 167, 139, 255), 2);
        var outer = new Rectangle(1, 1, Math.Max(1, ClientSize.Width - 3), Math.Max(1, ClientSize.Height - 3));
        args.Graphics.DrawRectangle(shadow, outer);
        args.Graphics.DrawRectangle(edge, outer);
    }
}
