using System.Globalization;
using System.Text.Json;
using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class DeepSeekProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.DeepSeek, "DeepSeek", "https://api.deepseek.com/user/balance", client)
{
    protected override IReadOnlyList<QuotaMetric> ParseBody(string json) => ParseBalance(json);
    public static IReadOnlyList<QuotaMetric> ParseBalance(string json)
    {
        using var doc = JsonDocument.Parse(json);
        return doc.RootElement.GetProperty("balance_infos").EnumerateArray().Select(b =>
        {
            var raw = b.GetProperty("total_balance");
            var balance = raw.ValueKind == JsonValueKind.String ? decimal.Parse(raw.GetString()!, CultureInfo.InvariantCulture) : raw.GetDecimal();
            return new QuotaMetric { Label = $"Balance ({b.GetProperty("currency").GetString()})", RemainingDisplay = balance.ToString(CultureInfo.InvariantCulture), IsRateLimited = balance <= 0 };
        }).ToArray();
    }
}
