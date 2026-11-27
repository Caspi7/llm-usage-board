using System.Globalization;
using System.Text.Json;
using System.Text.RegularExpressions;
using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class OpenAiCodexProvider(Func<string?>? customCodexPath = null) : IUsageProvider
{
    public ProviderId ProviderId => ProviderId.OpenAiCodex;
    public string DisplayName => "OpenAI Codex";
    public string CodexPath => ResolvePath(customCodexPath?.Invoke());
    public bool IsAvailable => Directory.Exists(CodexPath);
    public static string ResolvePath(string? path) => string.IsNullOrWhiteSpace(path)
        ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), ".codex")
        : path.StartsWith("~/", StringComparison.Ordinal) || path.StartsWith("~\\", StringComparison.Ordinal)
            ? Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.UserProfile), path[2..]) : Path.GetFullPath(path);

    public Task<ProviderUsageSnapshot> GetUsageAsync(ProviderConnectionConfig config, string? apiKey, CancellationToken cancellationToken = default)
        => Task.Run(() => Read(cancellationToken), cancellationToken);

    private ProviderUsageSnapshot Read(CancellationToken token)
    {
        ProviderUsageSnapshot Empty(ProviderStatus status, string message) => new() { ProviderId = ProviderId, DisplayName = DisplayName, SourceKind = "Local", Status = status, StatusMessage = message };
        if (!IsAvailable) return Empty(ProviderStatus.Offline, "Codex directory was not found.");
        try
        {
            string? model = null;
            var configPath = Path.Combine(CodexPath, "config.toml");
            if (File.Exists(configPath))
            {
                foreach (var line in File.ReadLines(configPath))
                {
                    if (line.TrimStart().StartsWith('[')) break;
                    var match = Regex.Match(line, "^\\s*model\\s*=\\s*[\"']([^\"']+)[\"']");
                    if (match.Success) model = match.Groups[1].Value;
                }
            }
            ProviderUsageSnapshot? latest = null;
            var sessions = Path.Combine(CodexPath, "sessions");
            if (Directory.Exists(sessions))
            {
                foreach (var path in Directory.EnumerateFiles(sessions, "*.jsonl", SearchOption.AllDirectories).OrderByDescending(File.GetLastWriteTimeUtc))
                {
                    token.ThrowIfCancellationRequested();
                    try
                    {
                        using var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
                        using var reader = new StreamReader(stream);
                        while (reader.ReadLine() is { } line)
                        {
                            token.ThrowIfCancellationRequested();
                            var snapshot = ParseTokenCount(line);
                            if (snapshot is not null && (latest is null || snapshot.LastUpdatedUtc >= latest.LastUpdatedUtc)) latest = snapshot;
                        }
                    }
                    catch (IOException) { /* A session can disappear or be locked while Codex rotates it. */ }
                }
            }
            return latest is null ? Empty(ProviderStatus.Warning, "Connected locally; no token-count event found.") with { PlanOrTier = model }
                : latest with { StatusMessage = model is null ? "Local Codex usage." : $"Local Codex usage · {model}" };
        }
        catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
        { return Empty(ProviderStatus.Offline, "Could not read the Codex session directory."); }
    }

    public static ProviderUsageSnapshot? ParseTokenCount(string json)
    {
        try
        {
            using var doc = JsonDocument.Parse(json);
            var root = doc.RootElement;
            if (!root.TryGetProperty("type", out var type) || type.GetString() != "event_msg" || !root.TryGetProperty("payload", out var payload)
                || !payload.TryGetProperty("type", out var payloadType) || payloadType.GetString() != "token_count") return null;
            var quotas = new List<QuotaMetric>();
            string? plan = null;
            if (payload.TryGetProperty("rate_limits", out var limits) && limits.ValueKind == JsonValueKind.Object)
            {
                if (limits.TryGetProperty("plan_type", out var planElement) && planElement.ValueKind == JsonValueKind.String) plan = planElement.GetString();
                foreach (var key in new[] { "primary", "secondary" })
                {
                    if (!limits.TryGetProperty(key, out var window) || window.ValueKind != JsonValueKind.Object) continue;
                    var used = window.GetProperty("used_percent").GetDouble();
                    var minutes = window.TryGetProperty("window_minutes", out var w) ? w.GetInt32() : 0;
                    DateTimeOffset? reset = window.TryGetProperty("resets_at", out var r) && r.TryGetInt64(out var unix) ? DateTimeOffset.FromUnixTimeSeconds(unix) : null;
                    quotas.Add(new() { Label = minutes switch { 300 => "5h Limit", 10080 => "Weekly Limit", _ => key == "primary" ? "Primary Limit" : "Secondary Limit" },
                        UsedPercent = Math.Clamp(used, 0, 100), UsedDisplay = used.ToString("0.##", CultureInfo.InvariantCulture) + "%", ResetsAtUtc = reset, IsRateLimited = used >= 100 });
                }
                if (limits.TryGetProperty("credits", out var credits) && credits.ValueKind == JsonValueKind.Object)
                {
                    var unlimited = credits.TryGetProperty("unlimited", out var u) && u.ValueKind == JsonValueKind.True;
                    var hasCredits = credits.TryGetProperty("has_credits", out var h) ? h.ValueKind == JsonValueKind.True : (bool?)null;
                    quotas.Add(new() { Label = "Credits", RemainingDisplay = unlimited ? "Unlimited" : credits.TryGetProperty("balance", out var balance) && balance.ValueKind != JsonValueKind.Null ? balance.ToString() : hasCredits == true ? "Available" : "Unavailable",
                        IsRateLimited = !unlimited && hasCredits == false });
                }
            }
            if (payload.TryGetProperty("info", out var info) && info.ValueKind == JsonValueKind.Object && info.TryGetProperty("total_token_usage", out var usage)
                && usage.TryGetProperty("total_tokens", out var total)) quotas.Add(new() { Label = "Session tokens", UsedDisplay = total.ToString() });
            var limited = quotas.Any(q => q.IsRateLimited && q.Label != "Credits");
            return new() { ProviderId = ProviderId.OpenAiCodex, DisplayName = "OpenAI Codex", SourceKind = "Local", PlanOrTier = plan, Quotas = quotas,
                Status = limited ? ProviderStatus.RateLimited : ProviderStatus.Ok, LastUpdatedUtc = root.TryGetProperty("timestamp", out var timestamp) && timestamp.TryGetDateTimeOffset(out var date) ? date.ToUniversalTime() : DateTimeOffset.MinValue };
        }
        catch (Exception ex) when (ex is JsonException or InvalidOperationException or KeyNotFoundException or FormatException or ArgumentOutOfRangeException or OverflowException) { return null; }
    }
}
