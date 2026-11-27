namespace LlmUsageBoard.Core.Models;

public enum ProviderId { OpenAiCodex, OpenAiApi, AnthropicClaude, GoogleGemini, OpenRouter, XaiGrok, DeepSeek, Mistral, Groq, GitHubModels }
public enum ProviderStatus { Ok, Warning, RateLimited, AuthError, Offline }
public enum AppTheme { System, Light, Dark, DarkBlue }

public sealed record ProviderConnectionConfig
{
    public ProviderId ProviderId { get; init; }
    public bool IsEnabled { get; set; }
    public bool HasSecret { get; set; }
    public string? CustomEndpoint { get; set; }
    public string? Notes { get; set; }
}

public sealed record QuotaMetric
{
    public string Label { get; init; } = "";
    public double? UsedPercent { get; init; }
    public string? UsedDisplay { get; init; }
    public string? LimitDisplay { get; init; }
    public string? RemainingDisplay { get; init; }
    public DateTimeOffset? ResetsAtUtc { get; init; }
    public bool IsRateLimited { get; init; }
}

public sealed record ProviderUsageSnapshot
{
    public ProviderId ProviderId { get; init; }
    public string DisplayName { get; init; } = "";
    public string SourceKind { get; init; } = "API";
    public ProviderStatus Status { get; init; }
    public string? StatusMessage { get; init; }
    public string? PlanOrTier { get; init; }
    public IReadOnlyList<QuotaMetric> Quotas { get; init; } = Array.Empty<QuotaMetric>();
    public DateTimeOffset LastUpdatedUtc { get; init; } = DateTimeOffset.UtcNow;
}

public sealed class AppSettings
{
    public AppTheme Theme { get; set; } = AppTheme.System;
    public int RefreshIntervalSeconds { get; set; } = 60;
    public bool AlwaysOnTop { get; set; } = true;
    public bool PinToDesktop { get; set; }
    public bool CompactMode { get; set; }
    public bool AutoCheckUpdates { get; set; } = true;
    public double? WindowLeft { get; set; }
    public double? WindowTop { get; set; }
    public double WindowWidth { get; set; } = 380;
    public double WindowHeight { get; set; } = 520;
    public Dictionary<ProviderId, bool> EnabledProviders { get; set; } = new() { [ProviderId.OpenAiCodex] = true };
    public string? CustomCodexPath { get; set; }
}
