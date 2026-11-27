using System.Text.Json;
using System.Text.Json.Serialization;
using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Services;

public sealed class SettingsService
{
    private static readonly JsonSerializerOptions Options = new() { WriteIndented = true, Converters = { new JsonStringEnumConverter() } };
    private readonly string _path;
    private readonly SemaphoreSlim _gate = new(1, 1);
    public SettingsService(string? path = null) => _path = path ?? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "LlmUsageBoard", "settings.json");
    public async Task<AppSettings> LoadAsync(CancellationToken cancellationToken = default)
    {
        await _gate.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            if (!File.Exists(_path)) return new();
            try
            {
                await using var stream = File.OpenRead(_path);
                var settings = await JsonSerializer.DeserializeAsync<AppSettings>(stream, Options, cancellationToken).ConfigureAwait(false) ?? new();
                settings.EnabledProviders ??= new();
                settings.RefreshIntervalSeconds = Math.Max(1, settings.RefreshIntervalSeconds);
                return settings;
            }
            catch (JsonException) { return new(); }
        }
        finally { _gate.Release(); }
    }
    public async Task SaveAsync(AppSettings settings, CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(settings);
        await _gate.WaitAsync(cancellationToken).ConfigureAwait(false);
        var temp = _path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            Directory.CreateDirectory(Path.GetDirectoryName(Path.GetFullPath(_path))!);
            await using (var stream = File.Create(temp))
                await JsonSerializer.SerializeAsync(stream, settings, Options, cancellationToken).ConfigureAwait(false);
            cancellationToken.ThrowIfCancellationRequested();
            File.Move(temp, _path, true);
        }
        finally { if (File.Exists(temp)) File.Delete(temp); _gate.Release(); }
    }
}
