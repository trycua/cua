using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Windows;
using System.Windows.Automation;
using System.Windows.Controls;
using System.Windows.Controls.Primitives;
using System.Windows.Input;
using System.Windows.Interop;

namespace CuaTestHarness.Wpf;

public partial class MainWindow : Window
{
    public static readonly RoutedUICommand AccelCmd =
        new("Accel", "AccelCmd", typeof(MainWindow));

    private int _counter;
    private int _accelCount;
    private int _clickCount;
    private int _rightClickCount;
    private bool _targetPointerSeen;
    private readonly ScenariosManifest _manifest;
    private readonly string? _fixtureStatePath;
    private readonly System.Windows.Threading.DispatcherTimer _fixtureStateTimer = new()
    {
        Interval = TimeSpan.FromMilliseconds(50)
    };

    public MainWindow()
    {
        _manifest = ScenariosManifest.Load();
        _fixtureStatePath = Environment.GetEnvironmentVariable("CUA_E2E_FIXTURE_STATE_PATH");
        InitializeComponent();

        Title = _manifest.Wpf.MainWindow.Title;
        AutomationProperties.SetAutomationId(this, _manifest.Wpf.MainWindow.AutomationId);
        _fixtureStateTimer.Tick += (_, _) =>
        {
            _fixtureStateTimer.Stop();
            PublishFixtureState();
        };

        CommandBindings.Add(new CommandBinding(AccelCmd, (s, e) =>
        {
            _accelCount++;
            LblAccelCount.Text = $"accel_fired={_accelCount}";
            PublishFixtureState();
        }));

        Loaded += OnLoaded;
    }

    private void OnLoaded(object sender, RoutedEventArgs e)
    {
        HwndHostSlot.Content = new NativeButtonHost("Native Win32 Child");

        // Hook WM_VSCROLL on the main HWND and route it into ScrollTall.
        // WPF's input system is purely routed-event based; it does not
        // translate WM_VSCROLL into a ScrollViewer scroll. cua-driver's
        // `scroll` tool delivers SB_LINEDOWN/SB_PAGEDOWN via
        // PostMessage(WM_VSCROLL), so without this hook the scroll never
        // takes effect on a WPF host. The hook lets us assert the
        // PostMessage actually arrived and was actionable.
        var source = HwndSource.FromHwnd(new WindowInteropHelper(this).Handle);
        source?.AddHook(OnWindowMessage);
        // Start with the deliberate decoy focused. Foreground element-addressed
        // keyboard tests must move focus to their exact UIA target after the
        // top-level activation; inheriting startup focus would hide that race.
        Keyboard.Focus(TxtDeferredInput);
        PublishFixtureState();
    }

    // Let the cursor test open and dismiss a dropdown without moving the
    // pointer or sending the driver another action while it is idle.
    private const int WM_CURSOR_POPUP = 0x8000 + 42;
    private const int WM_CURSOR_TOPMOST = 0x8000 + 43;
    private readonly Popup _cursorPopup = new()
    {
        Child = new Button { Content = "Popup item" },
        Placement = PlacementMode.Center,
        StaysOpen = true,
        AllowsTransparency = true,
    };

    private const int WM_VSCROLL    = 0x0115;
    private const int SB_LINEUP     = 0;
    private const int SB_LINEDOWN   = 1;
    private const int SB_PAGEUP     = 2;
    private const int SB_PAGEDOWN   = 3;

    private IntPtr OnWindowMessage(IntPtr hwnd, int msg, IntPtr wParam, IntPtr lParam, ref bool handled)
    {
        if (msg == WM_CURSOR_TOPMOST)
        {
            handled = true;
            Topmost = wParam != IntPtr.Zero;
            return Topmost ? new IntPtr(1) : IntPtr.Zero;
        }
        if (msg == WM_CURSOR_POPUP)
        {
            handled = true;
            // The increment button can be below the scroll viewport on small desktops.
            _cursorPopup.PlacementTarget = this;
            _cursorPopup.IsOpen = wParam != IntPtr.Zero;
            return _cursorPopup.IsOpen
                ? ((HwndSource)PresentationSource.FromVisual(_cursorPopup.Child)).Handle
                : IntPtr.Zero;
        }
        if (msg != WM_VSCROLL || ScrollTall == null) return IntPtr.Zero;
        int code = (int)((long)wParam & 0xFFFF);
        const double LINE = 16.0;  // ~one TextBlock line
        const double PAGE = 96.0;  // ScrollTall.Height
        double delta = code switch
        {
            SB_LINEDOWN => LINE,
            SB_LINEUP   => -LINE,
            SB_PAGEDOWN => PAGE,
            SB_PAGEUP   => -PAGE,
            _ => 0
        };
        if (delta != 0)
        {
            ScrollTall.ScrollToVerticalOffset(ScrollTall.VerticalOffset + delta);
            handled = true;
        }
        return IntPtr.Zero;
    }

    private void OnIncrementClick(object sender, RoutedEventArgs e)
    {
        _counter++;
        LblCounter.Text = $"counter={_counter}";
        PublishFixtureState();
    }

    private void OnResetClick(object sender, RoutedEventArgs e)
    {
        _counter = 0;
        LblCounter.Text = "counter=0";
        PublishFixtureState();
    }

    private void OnOpenMessageBoxClick(object sender, RoutedEventArgs e)
    {
        var title = _manifest.Get("message_box").ExpectedDialogTitle ?? "Harness MessageBox";
        MessageBox.Show(this,
            "Harness modal dialog. Click OK or Cancel.",
            title,
            MessageBoxButton.OKCancel,
            MessageBoxImage.Information);
    }

    private void OnOpenOwnedClick(object sender, RoutedEventArgs e)
    {
        var owned = new OwnedPopupWindow
        {
            Owner = this,
            Title = _manifest.Ctrl("owned_popup", "owned_window_title"),
        };
        AutomationProperties.SetAutomationId(owned, _manifest.Ctrl("owned_popup", "owned_window_aid"));
        owned.Show();
    }

    private void OnOpenLayeredClick(object sender, RoutedEventArgs e)
    {
        var layered = new LayeredPopupWindow
        {
            Owner = this,
            Title = _manifest.Ctrl("layered_popup", "layered_window_title"),
        };
        layered.Show();
    }

    private void OnSaveClick(object sender, RoutedEventArgs e)
    {
        // Intentionally a no-op except for logging — the test asserts on
        // the post-click UIA tree (button stays present, focus didn't shift).
        Title = $"{_manifest.Wpf.MainWindow.Title} [last_action=save]";
    }

    private void OnCancelClick(object sender, RoutedEventArgs e)
    {
        Title = $"{_manifest.Wpf.MainWindow.Title} [last_action=cancel]";
    }

    private void OnExitClick(object sender, RoutedEventArgs e)
    {
        Application.Current.Shutdown(0);
    }

    private void OnInputChanged(object sender, TextChangedEventArgs e)
    {
        LblInputMirror.Text = $"mirror={TxtInput.Text}";
        ScheduleFixtureStatePublish();
    }

    private void OnMultilineInputChanged(object sender, TextChangedEventArgs e)
    {
        ScheduleFixtureStatePublish();
    }

    private void ScheduleFixtureStatePublish()
    {
        if (string.IsNullOrWhiteSpace(_fixtureStatePath)) return;
        _fixtureStateTimer.Stop();
        _fixtureStateTimer.Start();
    }

    private void OnDeferredInputChanged(object sender, TextChangedEventArgs e)
    {
        LblDeferredInputMirror.Text = $"deferred_mirror={TxtDeferredInput.Text}";
        ScheduleFixtureStatePublish();
    }

    private void OnTargetLeftDown(object sender, MouseButtonEventArgs e)
    {
        _targetPointerSeen = true;
        _clickCount++;
        if (e.ClickCount >= 2)
        {
            LblLastAction.Text = "last_action=double_click";
        }
        else
        {
            LblLastAction.Text = "last_action=left_click";
        }
        LblClickCount.Text = $"clicks={_clickCount}";
        PublishFixtureState();
        // Don't mark handled — let the Button's own logic still run.
    }

    private void OnTargetClick(object sender, RoutedEventArgs e)
    {
        // A real pointer click already passed through PreviewMouseLeftButtonDown.
        // UIA Invoke raises Click directly, so count that path here. This gives
        // the PX-background row observable fixture state for both its foreground
        // geometry probe and its occluded delivery action.
        if (_targetPointerSeen)
        {
            _targetPointerSeen = false;
        }
        else
        {
            _clickCount++;
            LblLastAction.Text = "last_action=left_click";
            LblClickCount.Text = $"clicks={_clickCount}";
        }
        PublishFixtureState();
    }

    private void OnTargetDoubleClick(object sender, MouseButtonEventArgs e)
    {
        if (e.ChangedButton != MouseButton.Left) return;
        // Belt + suspenders: Button raises MouseDoubleClick separately from
        // the second MouseLeftButtonDown. Capturing both means even
        // back-end implementations that fire only one path still register.
        LblLastAction.Text = "last_action=double_click";
        LblClickCount.Text = $"clicks={_clickCount}";
        PublishFixtureState();
    }

    private void OnTargetRightDown(object sender, MouseButtonEventArgs e)
    {
        _rightClickCount++;
        LblLastAction.Text = $"last_action=right_click modifiers={Keyboard.Modifiers} right_clicks={_rightClickCount}";
        PublishFixtureState();
    }

    private void PublishFixtureState()
    {
        if (string.IsNullOrWhiteSpace(_fixtureStatePath)) return;

        var state = new Dictionary<string, object>
        {
            ["page-marker"] = new { text = "WPF_HARNESS_MARKER_v1" },
            ["lbl-counter"] = new { text = LblCounter?.Text ?? "counter=0" },
            ["lbl-last-action"] = new { text = LblLastAction?.Text ?? "last_action=none" },
            ["lbl-click-count"] = new { text = LblClickCount?.Text ?? "clicks=0" },
            ["lbl-accel-count"] = new { text = LblAccelCount?.Text ?? "accel_fired=0" },
            ["txt-input"] = new { text = TxtInput?.Text ?? "" },
            ["txt-deferred-input"] = new { text = TxtDeferredInput?.Text ?? "" },
            ["txt-multiline-input"] = new { text = TxtMultilineInput?.Text ?? "" },
        };
        try
        {
            var temporaryPath = $"{_fixtureStatePath}.{Environment.ProcessId}.tmp";
            File.WriteAllText(temporaryPath, JsonSerializer.Serialize(state));
            File.Move(temporaryPath, _fixtureStatePath, true);
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine($"WPF fixture state publish failed: {ex.Message}");
        }
    }

    private void OnScrollChanged(object sender, ScrollChangedEventArgs e)
    {
        if (sender is ScrollViewer sv)
        {
            LblScrollOffset.Text = $"scroll_offset={(int)sv.VerticalOffset}";
        }
    }

    private void OnSliderChanged(object sender, RoutedPropertyChangedEventArgs<double> e)
    {
        // Keyboard.Modifiers reads live GetKeyState, so a thumb drag with held
        // keys reports them for each move.
        LblSliderValue.Text = $"slider_value={(int)e.NewValue} modifiers={Keyboard.Modifiers}";
    }

    private void UpdateChkState()
    {
        // XAML init fires Checked on the IsChecked="True" RadioButton before
        // sibling named controls are wired up — guard against the partial
        // construction.
        if (ChkAgreed is null || RdoLow is null || LblChkState is null) return;
        var prio = RdoLow.IsChecked == true ? "Low"
                 : RdoMed?.IsChecked == true ? "Medium"
                 : RdoHigh?.IsChecked == true ? "High"
                 : "?";
        LblChkState.Text = $"agreed={ChkAgreed.IsChecked == true}, prio={prio}";
    }
    private void OnChkChanged(object sender, RoutedEventArgs e) => UpdateChkState();
    private void OnRadioChanged(object sender, RoutedEventArgs e) => UpdateChkState();

    private void OnComboChanged(object sender, SelectionChangedEventArgs e)
    {
        if (LblComboValue is null) return;
        if (CboColor?.SelectedItem is ComboBoxItem item)
        {
            LblComboValue.Text = $"color={item.Content}";
        }
    }

    private void OnListChanged(object sender, SelectionChangedEventArgs e)
    {
        if (LblListValue is null) return;
        var selected = LstItems?.SelectedItems
            .OfType<ListBoxItem>()
            .Select(item => item.Content?.ToString() ?? "")
            .Where(value => value.Length > 0);
        LblListValue.Text = $"selected={string.Join(",", selected ?? Enumerable.Empty<string>())}";
    }

    private void OnMenuFileNew(object sender, RoutedEventArgs e)  => LblMenuAction.Text = "menu_action=file_new";
    private void OnMenuFileOpen(object sender, RoutedEventArgs e) => LblMenuAction.Text = "menu_action=file_open";
    private void OnMenuEditCopy(object sender, RoutedEventArgs e) => LblMenuAction.Text = "menu_action=edit_copy";
    private void OnMenuWindowArrangeLeft(object sender, RoutedEventArgs e) => LblMenuAction.Text = "menu_action=window_arrange_left";

    private void OnCtxAction(object sender, RoutedEventArgs e)
    {
        if (sender is MenuItem mi)
        {
            var label = mi.Header?.ToString()?.Replace("_", "").ToLowerInvariant() ?? "?";
            LblMenuAction.Text = $"menu_action=ctx_{label}";
        }
    }
}
