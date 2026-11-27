using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class XaiGrokProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.XaiGrok, "xAI Grok", "https://api.x.ai/v1/models", client)
{
    
}
