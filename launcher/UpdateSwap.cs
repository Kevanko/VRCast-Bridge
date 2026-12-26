namespace VRCastBridge.Launcher;

internal static class UpdateSwap
{
    internal sealed class RestoreFailed(string old, Exception swap, Exception restore)
        : IOException($"Не удалось вернуть предыдущую версию из {old}: {restore.Message}",
            new AggregateException(swap, restore));

    internal static async Task Apply(string update, string target, Func<Task> stopServer, Action start)
    {
        // Готовим файл на том же томе, пока работает прежний сервер.
        var stage = target + "." + Guid.NewGuid().ToString("N") + ".part.exe";
        var old = target + ".old";
        try
        {
            await Task.Run(() =>
            {
                File.Copy(update, stage);
                // Неверную подпись отклоняем до остановки эфира.
                using var verified = ExecutableTrust.Open(stage);
            });
            File.Delete(old);
            await stopServer();
            var replaced = false;
            try
            {
                File.Replace(stage, target, old);
                replaced = true;
                // Между проверкой и заменой был вызов stopServer.
                // Проверяем конечный файл ещё раз и не отпускаем до запуска.
                using var verified = ExecutableTrust.Open(target);
                start();
            }
            catch (Exception swap)
            {
                // ReplaceFile может успеть перенести оригинал до ошибки.
                if (replaced || (!File.Exists(target) && File.Exists(old)))
                {
                    try { File.Move(old, target, overwrite: true); }
                    catch (Exception restore) { throw new RestoreFailed(old, swap, restore); }
                }
                throw;
            }
        }
        finally
        {
            try { File.Delete(stage); } catch { }
        }
    }
}
