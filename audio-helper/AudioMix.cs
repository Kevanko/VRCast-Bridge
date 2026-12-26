// WASAPI возвращает 48 кГц, PCM32, стерео. Изменяем компенсацию по числу
// обработанных кадров, а не по системному времени. В очереди после смены
// громкости ещё могут лежать старые пакеты без приглушения.
internal sealed class ProcessPcm
{
    private sealed record Setting(float Level);
    private volatile Setting _requested = new(1f);
    private Setting? _current;
    private float _gain = 1f;
    private float _step = 1f;
    private int _settle;
    private const int SettleFrames = 48000 * 60 / 1000;
    private const int RampFrames = 48000 * 100 / 1000;

    // Устанавливает поток управления сессиями. Пакеты читаются без блокировок.
    internal void SetLevel(float level)
    {
        level = float.IsFinite(level) ? Math.Clamp(level, 0.001f, 1f) : 1f;
        if (_requested.Level != level) _requested = new(level);
    }

    internal void Convert(ReadOnlySpan<int> input, Span<short> output, float streamGain)
    {
        var setting = _requested;
        var target = 1f / setting.Level;
        if (!ReferenceEquals(_current, setting))
        {
            _current = setting;
            _gain = 1f;
            _step = MathF.Pow(target, 1f / RampFrames);
            _settle = SettleFrames;
        }
        // Сессия могла смениться или регулятор Windows ещё не применился.
        // Слишком громкий блок пропускаем целиком без компенсации.
        if (target > 1f)
        {
            var limit = setting.Level * 2147483648f;
            foreach (var value in input)
                if (MathF.Abs(value) > limit)
                {
                    _gain = 1f;
                    _settle = SettleFrames + input.Length / 2;
                    break;
                }
        }
        var scale = streamGain / 65536f;
        for (var i = 0; i < input.Length; i += 2)
        {
            if (_settle > 0) _settle--;
            else if (_gain < target) _gain = Math.Min(target, _gain * _step);
            var factor = _gain * scale;
            output[i] = ToPcm16(input[i] * factor);
            output[i + 1] = ToPcm16(input[i + 1] * factor);
        }
    }

    private static short ToPcm16(float value) =>
        (short)Math.Clamp(MathF.Round(value), short.MinValue, short.MaxValue);
}

// Каналы WAVEFORMATEXTENSIBLE следуют порядку установленных битов маски.
// Если драйвер не вернул маску, используем типовую раскладку Windows.
internal sealed class StereoMix
{
    private readonly (float Left, float Right)[] _matrix;

    internal StereoMix(int channels, uint mask)
    {
        if (System.Numerics.BitOperations.PopCount(mask) != channels)
            mask = channels switch
            {
                3 => 0x7, 4 => 0x33, 5 => 0x37, 6 => 0x3f, 7 => 0x70f, 8 => 0x63f, _ => 0
            };
        _matrix = new (float, float)[channels];
        const float side = 0.70710678f;
        var back = (mask & 0x600) != 0 ? 0.5f : side;
        float left = 0, right = 0;
        for (var i = 0; i < channels; i++)
        {
            var speaker = mask & (0u - mask);
            mask ^= speaker;
            _matrix[i] = speaker switch
            {
                1 => (1f, 0f), 2 => (0f, 1f),             // передние
                4 => (side, side), 8 => (0.5f, 0.5f),     // центр, LFE
                16 => (back, 0f), 32 => (0f, back),      // тыл
                64 or 512 => (side, 0f), 128 or 1024 => (0f, side),
                _ => (0.5f, 0.5f)
            };
            left += _matrix[i].Left;
            right += _matrix[i].Right;
        }
        var scale = 1f / Math.Max(1f, Math.Max(left, right));
        for (var i = 0; i < channels; i++)
            _matrix[i] = (_matrix[i].Left * scale, _matrix[i].Right * scale);
    }

    internal int Mix(ReadOnlySpan<float> input, Span<float> output)
    {
        var frames = Math.Min(input.Length / _matrix.Length, output.Length / 2);
        for (int frame = 0, index = 0; frame < frames; frame++)
        {
            float left = 0, right = 0;
            foreach (var pair in _matrix)
            {
                var sample = input[index++];
                left += sample * pair.Left;
                right += sample * pair.Right;
            }
            output[frame * 2] = left;
            output[frame * 2 + 1] = right;
        }
        return frames * 2;
    }
}
