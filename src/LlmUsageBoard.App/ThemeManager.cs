using System;
using System.Windows;
using Microsoft.Win32;

namespace LlmUsageBoard.App;

public sealed class ThemeManager : IDisposable
{
    private ResourceDictionary? current;
    public BoardTheme Selected { get; private set; }
    public event Action? Changed;
    public ThemeManager() => SystemEvents.UserPreferenceChanged += PreferencesChanged;
    public void Apply(BoardTheme theme)
    {
        Selected = theme;
        var resolved = theme == BoardTheme.System ? ResolveWindowsTheme() : theme;
        var next = new ResourceDictionary { Source = new Uri($"pack://application:,,,/LlmUsageBoard.App;component/Themes/{resolved}.xaml", UriKind.Absolute) };
        var dictionaries = Application.Current.Resources.MergedDictionaries;
        if (current is not null) dictionaries.Remove(current);
        dictionaries.Add(next); current = next;
        Changed?.Invoke();
    }
    private static BoardTheme ResolveWindowsTheme()
    {
        try
        {
            using var key = Registry.CurrentUser.OpenSubKey(@"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
            return key?.GetValue("AppsUseLightTheme") is int value && value == 0 ? BoardTheme.Dark : BoardTheme.Light;
        }
        catch (System.Security.SecurityException) { return BoardTheme.Light; }
    }
    private void PreferencesChanged(object sender, UserPreferenceChangedEventArgs e)
    {
        if (Selected == BoardTheme.System) Application.Current.Dispatcher.BeginInvoke(new Action(() => Apply(BoardTheme.System)));
    }
    public void Dispose() => SystemEvents.UserPreferenceChanged -= PreferencesChanged;
}
