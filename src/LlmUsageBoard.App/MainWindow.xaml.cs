using System;
using System.ComponentModel;
using System.Windows;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;
using System.Windows.Media;

namespace LlmUsageBoard.App;

public partial class MainWindow : Window
{
    private readonly BoardController board;
    public MainWindow(BoardController board)
    {
        this.board = board;
        InitializeComponent();
        DataContext = board;
        var s = board.Settings;
        var area = SystemParameters.WorkArea;
        var desktop = new Rect(SystemParameters.VirtualScreenLeft, SystemParameters.VirtualScreenTop,
            SystemParameters.VirtualScreenWidth, SystemParameters.VirtualScreenHeight);
        Width = Math.Clamp(double.IsFinite(s.Width) ? s.Width : 560, MinWidth, Math.Max(MinWidth, area.Width));
        Height = Math.Clamp(double.IsFinite(s.Height) ? s.Height : 640, MinHeight, Math.Max(MinHeight, area.Height));
        Left = Math.Clamp(double.IsFinite(s.Left) ? s.Left : area.Left, desktop.Left, Math.Max(desktop.Left, desktop.Right - Width));
        Top = Math.Clamp(double.IsFinite(s.Top) ? s.Top : area.Top, desktop.Top, Math.Max(desktop.Top, desktop.Bottom - Height));
    }
    private void DragBoard(object sender, MouseButtonEventArgs e)
    {
        DependencyObject? target = e.OriginalSource as DependencyObject;
        while (target is not null && target != this)
        {
            if (target is ButtonBase or TextBoxBase or PasswordBox or ScrollBar or Thumb) return;
            target = VisualTreeHelper.GetParent(target);
        }
        if (e.LeftButton == MouseButtonState.Pressed) { DragMove(); SavePlacement(); }
    }
    public void SavePlacement()
    {
        if (WindowState != WindowState.Normal || !IsLoaded) return;
        board.Settings.Left = Left; board.Settings.Top = Top;
        board.Settings.Width = ActualWidth; board.Settings.Height = ActualHeight;
        board.Save();
    }
    private async void Refresh_Click(object sender, RoutedEventArgs e) => await board.RefreshAsync();
    private void Theme_Click(object sender, RoutedEventArgs e) => board.CycleTheme();
    private void Compact_Click(object sender, RoutedEventArgs e) => board.Compact = !board.Compact;
    private void Pin_Click(object sender, RoutedEventArgs e) => board.Pinned = !board.Pinned;
    private void Connections_Click(object sender, RoutedEventArgs e) => App.Instance.ShowConnections();
    private void Updates_Click(object sender, RoutedEventArgs e) => App.Instance.ShowConnections(true);
    private void Minimize_Click(object sender, RoutedEventArgs e) { SavePlacement(); Hide(); }
    private void Window_StateChanged(object? sender, EventArgs e)
    {
        if (WindowState == WindowState.Minimized) { Hide(); WindowState = WindowState.Normal; }
    }
    private void Window_Closing(object? sender, CancelEventArgs e)
    {
        SavePlacement();
        if (!App.Instance.IsQuitting) { e.Cancel = true; Hide(); }
    }
}
