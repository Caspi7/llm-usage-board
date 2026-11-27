using System.Globalization;
using System.Net;
using System.Net.Http.Headers;
using System.Text.Json;
using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public abstract class HttpUsageProvider : IUsageProvider
{
    private static readonly HttpClient SharedClient = new() { Timeout = TimeSpan.FromSeconds(30) };
    private readonly HttpClient _client;
    private readonly string _endpoint;
    protected HttpUsageProvider(ProviderId id, string name, string endpoint, HttpClient? client)
        => (ProviderId, DisplayName, _endpoint, _client) = (id, name, endpoint, client ?? SharedClient);
    public ProviderId ProviderId { get; }
    public string DisplayName { get; }
    protected virtual void Authenticate(HttpRequestMessage request, string key) => request.Headers.Authorization = new AuthenticationHeaderValue("Bearer", key);
    protected virtual IReadOnlyList<QuotaMetric> ParseBody(string json) => Array.Empty<QuotaMetric>();

    public async Task<ProviderUsageSnapshot> GetUsageAsync(ProviderConnectionConfig config, string? apiKey, CancellationToken cancellationToken = default)
    {
        ProviderUsageSnapshot Result(ProviderStatus status, string message, IReadOnlyList<QuotaMetric>? quotas = null) => new()
        { ProviderId = ProviderId, DisplayName = DisplayName, Status = status, StatusMessage = message, Quotas = quotas ?? Array.Empty<QuotaMetric>() };
        if (string.IsNullOrWhiteSpace(apiKey)) return Result(ProviderStatus.AuthError, "Configure an API key.");
        if (!Uri.TryCreate(config.CustomEndpoint ?? _endpoint, UriKind.Absolute, out var endpoint) || endpoint.Scheme != Uri.UriSchemeHttps)
            return Result(ProviderStatus.Warning, "The endpoint must be an absolute HTTPS URL.");
        try
        {
            using var request = new HttpRequestMessage(HttpMethod.Get, endpoint);
            Authenticate(request, apiKey);
            request.Headers.UserAgent.ParseAdd("LlmUsageBoard/1.0");
            using var response = await _client.SendAsync(request, HttpCompletionOption.ResponseHeadersRead, cancellationToken).ConfigureAwait(false);
            var quotas = ParseRateLimitHeaders(response).ToList();
            if (response.StatusCode is HttpStatusCode.Unauthorized or HttpStatusCode.Forbidden)
                return Result(ProviderStatus.AuthError, "The API key was rejected or lacks access.", quotas);
            if (response.StatusCode == HttpStatusCode.TooManyRequests)
                return Result(ProviderStatus.RateLimited, "The provider rate limit was reached.", quotas);
            if (!response.IsSuccessStatusCode)
                return Result((int)response.StatusCode >= 500 ? ProviderStatus.Offline : ProviderStatus.Warning, $"Provider returned HTTP {(int)response.StatusCode}.", quotas);
            quotas.AddRange(ParseBody(await response.Content.ReadAsStringAsync(cancellationToken).ConfigureAwait(false)));
            var limited = quotas.Any(q => q.IsRateLimited);
            return Result(limited ? ProviderStatus.RateLimited : ProviderStatus.Ok,
                quotas.Count == 0 ? "Connected. This endpoint did not report quota information." : "Usage retrieved.", quotas);
        }
        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested) { return Result(ProviderStatus.Offline, "The provider request timed out."); }
        catch (HttpRequestException) { return Result(ProviderStatus.Offline, "Could not reach the provider."); }
        catch (Exception ex) when (ex is JsonException or FormatException or OverflowException or InvalidOperationException or KeyNotFoundException)
        { return Result(ProviderStatus.Warning, "The provider returned an unrecognized response."); }
    }

    public static IReadOnlyList<QuotaMetric> ParseRateLimitHeaders(HttpResponseMessage response)
    {
        var headers = response.Headers.Concat(response.Content.Headers).ToDictionary(h => h.Key, h => h.Value.FirstOrDefault() ?? "", StringComparer.OrdinalIgnoreCase);
        var groups = new Dictionary<string, Dictionary<string, string>>(StringComparer.OrdinalIgnoreCase);
        foreach (var (name, value) in headers)
        {
            var prefix = new[] { "x-ratelimit-", "anthropic-ratelimit-" }.FirstOrDefault(p => name.StartsWith(p, StringComparison.OrdinalIgnoreCase));
            if (prefix is null) continue;
            var rest = name[prefix.Length..];
            foreach (var field in new[] { "limit", "remaining", "reset", "used" })
            {
                string? group = rest.Equals(field, StringComparison.OrdinalIgnoreCase) ? "requests"
                    : rest.StartsWith(field + "-", StringComparison.OrdinalIgnoreCase) ? rest[(field.Length + 1)..]
                    : rest.EndsWith("-" + field, StringComparison.OrdinalIgnoreCase) ? rest[..^(field.Length + 1)] : null;
                if (group is null) continue;
                if (!groups.TryGetValue(group, out var values)) groups[group] = values = new(StringComparer.OrdinalIgnoreCase);
                values[field] = value;
                break;
            }
        }
        return groups.Select(pair =>
        {
            var v = pair.Value;
            var limit = Number(v.GetValueOrDefault("limit"));
            var remaining = Number(v.GetValueOrDefault("remaining"));
            var used = Number(v.GetValueOrDefault("used")) ?? (limit.HasValue && remaining.HasValue ? limit - remaining : null);
            return new QuotaMetric { Label = pair.Key, LimitDisplay = v.GetValueOrDefault("limit"), RemainingDisplay = v.GetValueOrDefault("remaining"),
                UsedDisplay = used?.ToString("G", CultureInfo.InvariantCulture), UsedPercent = limit > 0 && used.HasValue ? Math.Clamp(100 * used.Value / limit.Value, 0, 100) : null,
                ResetsAtUtc = ParseReset(v.GetValueOrDefault("reset")), IsRateLimited = remaining <= 0 };
        }).ToArray();
    }
    private static double? Number(string? value) => double.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out var n) && double.IsFinite(n) ? n : null;
    private static DateTimeOffset? ParseReset(string? value)
    {
        if (string.IsNullOrWhiteSpace(value)) return null;
        if (DateTimeOffset.TryParse(value, CultureInfo.InvariantCulture, DateTimeStyles.AssumeUniversal, out var date)) return date.ToUniversalTime();
        if (Number(value) is double seconds)
        {
            try { return seconds > 1_000_000_000 ? DateTimeOffset.FromUnixTimeSeconds((long)seconds) : DateTimeOffset.UtcNow.AddSeconds(seconds); }
            catch (ArgumentOutOfRangeException) { return null; }
        }
        var matches = System.Text.RegularExpressions.Regex.Matches(value, @"(\d+(?:\.\d+)?)(ms|s|m|h|d)");
        if (string.Concat(matches.Select(m => m.Value)) != value) return null;
        var total = matches.Sum(m => double.Parse(m.Groups[1].Value, CultureInfo.InvariantCulture) * (m.Groups[2].Value switch { "ms" => .001, "m" => 60, "h" => 3600, "d" => 86400, _ => 1 }));
        try { return DateTimeOffset.UtcNow.AddSeconds(total); } catch (ArgumentOutOfRangeException) { return null; }
    }
}
