using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Threading;
using System.Windows;
using System.Windows.Controls;

namespace LlmUsageBoard.App;

public partial class ConnectionsWindow : Window
{
    private readonly BoardController board;
    private readonly Dictionary<ProviderConnection, PasswordBox> keyBoxes = new();
    private readonly CancellationTokenSource lifetime = new();
    private bool ready;
    public ConnectionsWindow(BoardController board, bool updates = false)
    {
        this.board = board;
        InitializeComponent();
        DataContext = board;
        ThemeSelect.SelectedValue = board.Settings.Theme.ToString();
        IntervalSelect.SelectedValue = board.Settings.RefreshSeconds.ToString();
        Tabs.SelectedIndex = updates ? 1 : 0;
        foreach (var c in board.Settings.Connections)
            c.Status = c.IsLocal ? (c.Configured ? "Local folder detected · test to verify session" : "Local folder not detected") : (c.Configured ? "Key saved · not tested" : "No API key");
        ready = true;
        Closed += (_, _) => { lifetime.Cancel(); lifetime.Dispose(); };
    }
    public void ShowUpdates() => Tabs.SelectedIndex = 1;
    private void KeyBox_Loaded(object sender, RoutedEventArgs e)
    {
        var box = (PasswordBox)sender;
        if (box.DataContext is ProviderConnection c) keyBoxes[c] = box;
    }
    private void KeyBox_Changed(object sender, RoutedEventArgs e)
    {
        if (ready) SaveMessage.Text = "Unsaved key changes";
    }
    private bool SaveKey(ProviderConnection c)
    {
        if (!keyBoxes.TryGetValue(c, out var box) || string.IsNullOrWhiteSpace(box.Password)) return true;
        try
        {
            board.Store.StoreKey(c, box.Password.Trim());
            box.Clear(); c.KeyChanged(); return true;
        }
        catch (Exception ex) when (ex is System.Security.Cryptography.CryptographicException or System.IO.IOException or UnauthorizedAccessException)
        { SaveMessage.Text = "Windows could not encrypt the key. Try again."; return false; }
    }
    private async void Test_Click(object sender, RoutedEventArgs e)
    {
        var c = (ProviderConnection)((Button)sender).DataContext;
        if (c.Busy || !SaveKey(c)) return;
        c.Busy = true; c.Status = "Testing…";
        try
        {
            if (!c.Configured) { c.Status = c.IsLocal ? "Codex folder not found" : "Enter an API key first"; return; }
            if (!board.Save()) { SaveMessage.Text = board.Message; return; }
            var result = await board.Services.TestAsync(c, c.IsLocal ? "" : board.Store.LoadKey(c), lifetime.Token);
            c.SetTestResult(result.Success, result.Message);
        }
        catch (OperationCanceledException) { }
        catch (Exception) { c.SetTestResult(false, "Connection test failed. Check the key or local sign-in and retry."); }
        finally { c.Busy = false; }
    }
    private void Detect_Click(object sender, RoutedEventArgs e)
    {
        var c = (ProviderConnection)((Button)sender).DataContext;
        c.CustomPath = "";
        // Refresh the path binding after a programmatic reset.
        c.PathChanged();
        c.Status = c.Configured ? "Local folder detected · test to verify session" : "No ~/.codex folder found. Sign in with Codex first or enter a custom folder.";
    }
    private void RemoveKey_Click(object sender, RoutedEventArgs e)
    {
        var c = (ProviderConnection)((Button)sender).DataContext;
        try { board.Store.RemoveKey(c); }
        catch (Exception ex) when (ex is System.Security.Cryptography.CryptographicException or System.IO.IOException or UnauthorizedAccessException)
        { SaveMessage.Text = "Windows could not remove the saved key. Try again."; return; }
        if (keyBoxes.TryGetValue(c, out var box)) box.Clear();
        c.Status = "Saved key removed";
        if (!board.Save()) SaveMessage.Text = board.Message;
    }
    private void Theme_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (ready && ThemeSelect.SelectedValue is string theme && Enum.TryParse<BoardTheme>(theme, out var selected)) board.ApplyTheme(selected);
    }
    private void Interval_Changed(object sender, SelectionChangedEventArgs e)
    {
        if (ready && IntervalSelect.SelectedValue is string interval && int.TryParse(interval, out var seconds)) board.Settings.RefreshSeconds = seconds;
    }
    private async void Update_Click(object sender, RoutedEventArgs e) => await board.CheckOrInstallUpdateAsync();
    private void Save_Click(object sender, RoutedEventArgs e) => Close();
    private async void Window_Closing(object? sender, CancelEventArgs e)
    {
        if (!App.Instance.IsQuitting)
        {
            foreach (var c in board.Settings.Connections) if (!SaveKey(c)) { e.Cancel = true; return; }
            if (!board.Save()) { SaveMessage.Text = board.Message; e.Cancel = true; return; }
        }
        if (!App.Instance.IsQuitting) await board.RefreshAsync();
    }
}
