using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class MistralProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.Mistral, "Mistral", "https://api.mistral.ai/v1/models", client)
{
    
}
