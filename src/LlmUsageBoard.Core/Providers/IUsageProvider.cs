using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public interface IUsageProvider
{
    ProviderId ProviderId { get; }
    string DisplayName { get; }
    Task<ProviderUsageSnapshot> GetUsageAsync(ProviderConnectionConfig config, string? apiKey, CancellationToken cancellationToken = default);
}
