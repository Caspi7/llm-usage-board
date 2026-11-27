using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class GitHubModelsProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.GitHubModels, "GitHub Models", "https://models.github.ai/catalog/models", client)
{
    
}
