using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;

namespace VRCastBridge.Launcher;

// Проверяем именно сертификат подписи, проверенной Windows. Держим файл
// открытым без права записи и удаления до завершения Process.Start.
internal static class ExecutableTrust
{
    // SHA-256 launcher/assets/vrcast-code-signing.cer. Обновлять вместе с сервером.
    private const string Publisher = "422E05DD76DC5CD4DF3EC0815D5FF5F1F77843DB32D4A2CC0B27E665829B768B";
    private const int UntrustedRoot = unchecked((int)0x800B0109);

    internal static FileStream Open(string path, bool microsoft = false)
    {
        var file = File.OpenRead(path);
        try
        {
            Verify(file, microsoft);
            return file;
        }
        catch { file.Dispose(); throw; }
    }

    private static void Verify(FileStream file, bool microsoft)
    {
        var action = new Guid("00AAC56B-CD44-11D0-8CC2-00C04FC295EE"); // WINTRUST_ACTION_GENERIC_VERIFY_V2
        var info = new FileInfoNative
        {
            Size = Marshal.SizeOf<FileInfoNative>(), Path = file.Name, Handle = file.SafeFileHandle.DangerousGetHandle()
        };
        var data = new TrustData
        {
            Size = Marshal.SizeOf<TrustData>(), UiChoice = 2, Choice = 1, StateAction = 1,
            ProviderFlags = 0x1000, // WTD_CACHE_ONLY_URL_RETRIEVAL
            File = Marshal.AllocHGlobal(info.Size)
        };
        try
        {
            Marshal.StructureToPtr(info, data.File, false);
            var result = WinVerifyTrust(-1, ref action, ref data);
            // У VRCast самоподписанный сертификат. Исключение только для
            // недоверенного корня при точном совпадении закреплённого ключа.
            if (result != 0 && (microsoft || result != UntrustedRoot))
                throw new InvalidDataException($"Подпись {Path.GetFileName(file.Name)} недействительна (0x{result:X8}).");
            var provider = data.State == 0 ? 0 : WTHelperProvDataFromStateData(data.State);
            var signer = provider == 0 ? 0 : WTHelperGetProvSignerFromChain(provider, 0, false, 0);
            var cert = signer == 0 ? 0 : WTHelperGetProvCertFromChain(signer, 0);
            var handle = cert == 0 ? 0 : Marshal.PtrToStructure<ProviderCert>(cert).Context;
            if (handle == 0) throw new InvalidDataException("Сертификат подписанта не найден.");
            using var certificate = new X509Certificate2(handle);
            var valid = microsoft
                ? certificate.GetNameInfo(X509NameType.SimpleName, false) == "Microsoft Corporation"
                : certificate.GetCertHashString(HashAlgorithmName.SHA256) == Publisher;
            if (!valid) throw new InvalidDataException("Неизвестный издатель программы.");
        }
        finally
        {
            if (data.State != 0)
            {
                data.StateAction = 2; // WTD_STATEACTION_CLOSE
                WinVerifyTrust(-1, ref action, ref data);
            }
            Marshal.DestroyStructure<FileInfoNative>(data.File);
            Marshal.FreeHGlobal(data.File);
            GC.KeepAlive(file);
        }
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct FileInfoNative
    {
        public int Size;
        public string Path;
        public nint Handle, KnownSubject;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct TrustData
    {
        public int Size;
        public nint Callback, Client;
        public int UiChoice, RevocationChecks, Choice;
        public nint File;
        public int StateAction;
        public nint State, UrlReference;
        public int ProviderFlags, UiContext;
        public nint SignatureSettings;
    }

    // Читается только начало CRYPT_PROVIDER_CERT.
    [StructLayout(LayoutKind.Sequential)]
    private struct ProviderCert { public int Size; public nint Context; }

    [DllImport("wintrust.dll", ExactSpelling = true)]
    private static extern int WinVerifyTrust(nint window, ref Guid action, ref TrustData data);
    [DllImport("wintrust.dll", ExactSpelling = true)]
    private static extern nint WTHelperProvDataFromStateData(nint state);
    [DllImport("wintrust.dll", ExactSpelling = true)]
    private static extern nint WTHelperGetProvSignerFromChain(nint provider, int index, bool counterSigner, int counterIndex);
    [DllImport("wintrust.dll", ExactSpelling = true)]
    private static extern nint WTHelperGetProvCertFromChain(nint signer, int index);
}
