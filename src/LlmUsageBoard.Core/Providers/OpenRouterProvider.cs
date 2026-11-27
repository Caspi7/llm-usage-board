using System.Globalization;
using System.Text.Json;
using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class OpenRouterProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.OpenRouter, "OpenRouter", "https://openrouter.ai/api/v1/credits", client)
{
    protected override IReadOnlyList<QuotaMetric> ParseBody(string json) => ParseCredits(json);
    public static IReadOnlyList<QuotaMetric> ParseCredits(string json)
    {
        using var doc = JsonDocument.Parse(json);
        var data = doc.RootElement.GetProperty("data");
        var total = data.GetProperty("total_credits").GetDecimal();
        var used = data.GetProperty("total_usage").GetDecimal();
        return new[] { new QuotaMetric { Label = "Credits (USD)", UsedDisplay = used.ToString(CultureInfo.InvariantCulture), LimitDisplay = total.ToString(CultureInfo.InvariantCulture),
            RemainingDisplay = (total - used).ToString(CultureInfo.InvariantCulture), UsedPercent = total > 0 ? (double)Math.Clamp(100 * used / total, 0, 100) : null, IsRateLimited = used >= total } };
    }
}
