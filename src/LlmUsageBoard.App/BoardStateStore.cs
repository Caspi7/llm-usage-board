using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading.Tasks;
using LlmUsageBoard.Core.Models;
using LlmUsageBoard.Core.Security;
using LlmUsageBoard.Core.Services;

namespace LlmUsageBoard.App;

/// <summary>Maps UI state to Core settings; all API keys live only in DpapiSecretStore.</summary>
public sealed class BoardStateStore
{
    private readonly SettingsService settingsService;
    public DpapiSecretStore Secrets { get; }
    public BoardStateStore(string? dataDirectory = null)
    {
        settingsService = new SettingsService(dataDirectory is null ? null : Path.Combine(dataDirectory, "settings.json"));
        Secrets = new DpapiSecretStore(dataDirectory is null ? null : Path.Combine(dataDirectory, "secrets.dat"));
    }
    public BoardSettings Current { get; private set; } = new();
    public string? LoadWarning { get; private set; }
    private static readonly (string Id, string Name, ProviderId CoreId)[] Catalog =
    {
        ("codex", "OpenAI Codex", ProviderId.OpenAiCodex), ("openai", "OpenAI API", ProviderId.OpenAiApi),
        ("anthropic", "Anthropic Claude", ProviderId.AnthropicClaude), ("gemini", "Google Gemini", ProviderId.GoogleGemini),
        ("openrouter", "OpenRouter", ProviderId.OpenRouter), ("xai", "xAI Grok", ProviderId.XaiGrok),
        ("deepseek", "DeepSeek", ProviderId.DeepSeek), ("mistral", "Mistral", ProviderId.Mistral),
        ("groq", "Groq", ProviderId.Groq), ("github", "GitHub Models", ProviderId.GitHubModels)
    };
    public static ProviderId CoreId(string id) => Catalog.First(p => p.Id == id).CoreId;
    public static string UiId(ProviderId id) => Catalog.First(p => p.CoreId == id).Id;
    public BoardSettings Load()
    {
        AppSettings settings;
        try { settings = Task.Run(() => settingsService.LoadAsync()).GetAwaiter().GetResult(); }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        { LoadWarning = "Saved settings could not be read. Check access to the app's local data folder."; settings = new(); }
        var result = new BoardSettings
        {
            Theme = Enum.IsDefined(settings.Theme) ? (BoardTheme)settings.Theme : BoardTheme.System,
            RefreshSeconds = new[] { 15, 30, 60, 120 }.Contains(settings.RefreshIntervalSeconds) ? settings.RefreshIntervalSeconds : 60,
            AutoCheckUpdates = settings.AutoCheckUpdates, Topmost = settings.AlwaysOnTop, Compact = settings.CompactMode,
            Left = settings.WindowLeft ?? 100, Top = settings.WindowTop ?? 100,
            Width = settings.WindowWidth, Height = settings.WindowHeight
        };
        foreach (var p in Catalog)
        {
            var c = new ProviderConnection
            {
                Id = p.Id, Name = p.Name, IsLocal = p.CoreId == ProviderId.OpenAiCodex,
                Enabled = settings.EnabledProviders.GetValueOrDefault(p.CoreId),
                CustomPath = p.CoreId == ProviderId.OpenAiCodex ? settings.CustomCodexPath ?? "" : ""
            };
            if (!c.IsLocal)
            {
                try { c.HasSavedKey = Secrets.HasSecret(p.CoreId); }
                catch (Exception ex) when (ex is IOException or UnauthorizedAccessException or System.Security.Cryptography.CryptographicException)
                { c.Status = "Saved key could not be unlocked"; LoadWarning = "Windows could not unlock saved keys. Re-enter keys in Connections."; }
            }
            result.Connections.Add(c);
        }
        return Current = result;
    }
    public AppSettings ToCore(IEnumerable<ProviderConnection>? connections = null) => new()
    {
        Theme = (AppTheme)Current.Theme, RefreshIntervalSeconds = Current.RefreshSeconds,
        AlwaysOnTop = Current.Topmost, CompactMode = Current.Compact, AutoCheckUpdates = Current.AutoCheckUpdates,
        WindowLeft = Current.Left, WindowTop = Current.Top, WindowWidth = Current.Width, WindowHeight = Current.Height,
        CustomCodexPath = Current.Connections.FirstOrDefault(c => c.IsLocal) is { } local && !string.IsNullOrWhiteSpace(local.CustomPath) ? local.EffectivePath : null,
        EnabledProviders = (connections ?? Current.Connections).ToDictionary(c => CoreId(c.Id), c => c.Enabled)
    };
    public void Save(BoardSettings settings)
    {
        Current = settings;
        var mapped = ToCore();
        // Core's asynchronous stream disposal must not capture the WPF synchronization context.
        Task.Run(() => settingsService.SaveAsync(mapped)).GetAwaiter().GetResult();
    }
    public void StoreKey(ProviderConnection connection, string secret)
    { Secrets.Store(CoreId(connection.Id), secret); connection.HasSavedKey = true; connection.KeyChanged(); }
    public void RemoveKey(ProviderConnection connection)
    { Secrets.Delete(CoreId(connection.Id)); connection.HasSavedKey = false; connection.KeyChanged(); }
    public string LoadKey(ProviderConnection connection) => Secrets.Load(CoreId(connection.Id)) ?? "";
}
