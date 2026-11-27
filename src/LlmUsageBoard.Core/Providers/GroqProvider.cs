using LlmUsageBoard.Core.Models;

namespace LlmUsageBoard.Core.Providers;

public sealed class GroqProvider(HttpClient? client = null) : HttpUsageProvider(ProviderId.Groq, "Groq", "https://api.groq.com/openai/v1/models", client)
{
    
}
