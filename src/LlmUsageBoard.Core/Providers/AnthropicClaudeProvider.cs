using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class AnthropicClaudeProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.AnthropicClaude, "Anthropic Claude", "https://api.anthropic.com/v1/models", client)
{
    protected override void Authenticate(HttpRequestMessage request, string key) { request.Headers.Add("x-api-key", key); request.Headers.Add("anthropic-version", "2023-06-01"); }
}
