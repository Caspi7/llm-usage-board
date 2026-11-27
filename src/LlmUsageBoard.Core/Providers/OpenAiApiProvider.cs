using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class OpenAiApiProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.OpenAiApi, "OpenAI API", "https://api.openai.com/v1/models", client)
{
    
}
