using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

namespace NovaQa
{
    [StructLayout(LayoutKind.Sequential)]
    public struct Rect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
        public int Width { get { return Right - Left; } }
        public int Height { get { return Bottom - Top; } }
        public override string ToString()
        {
            return string.Format("{0},{1},{2},{3}", Left, Top, Width, Height);
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct Point
    {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct MouseInput
    {
        public int dx;
        public int dy;
        public uint mouseData;
        public uint dwFlags;
        public uint time;
        public UIntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct KeyInput
    {
        public ushort wVk;
        public ushort wScan;
        public uint dwFlags;
        public uint time;
        public UIntPtr dwExtraInfo;
    }

    [StructLayout(LayoutKind.Explicit)]
    struct InputUnion
    {
        [FieldOffset(0)] public MouseInput mi;
        [FieldOffset(0)] public KeyInput ki;
        [FieldOffset(0)] public IntPtr hi;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct Input
    {
        public uint type;
        public InputUnion u;
    }

    public sealed class Shot
    {
        public string Path;
        public string Timestamp;
        public string Resolution;
        public string WindowRect;
        public string Monitor;
        public string MonitorBounds;
        public int Width;
        public int Height;
        public string Crop;
    }

    public static class Native
    {
        private const uint WM_NULL = 0x0000;
        private const uint WM_CLOSE = 0x0010;
        private const uint SMTO_ABORTIFHUNG = 0x0002;
        private const uint SMTO_ERRORONEXIT = 0x0020;
        private const uint INPUT_MOUSE = 0;
        private const uint INPUT_KEYBOARD = 1;
        private const uint KEYEVENTF_EXTENDEDKEY = 0x0001;
        private const uint KEYEVENTF_KEYUP = 0x0002;
        private const uint KEYEVENTF_UNICODE = 0x0004;
        private const uint MOUSEEVENTF_MOVE = 0x0001;
        private const uint MOUSEEVENTF_ABSOLUTE = 0x8000;
        private const uint MOUSEEVENTF_LEFTDOWN = 0x0002;
        private const uint MOUSEEVENTF_LEFTUP = 0x0004;
        private const uint MOUSEEVENTF_RIGHTDOWN = 0x0008;
        private const uint MOUSEEVENTF_RIGHTUP = 0x0010;
        private const uint MOUSEEVENTF_WHEEL = 0x0800;
        private const int SW_RESTORE = 9;
        private const uint SWP_NOZORDER = 0x0004;
        private const uint SWP_NOACTIVATE = 0x0010;

        private delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);

        [DllImport("user32.dll")]
        private static extern bool GetCursorPos(out Point point);

        [DllImport("user32.dll")]
        private static extern IntPtr GetForegroundWindow();

        [DllImport("user32.dll")]
        private static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);

        [DllImport("user32.dll")]
        private static extern bool BringWindowToTop(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern void SwitchToThisWindow(IntPtr hwnd, bool altTab);

        [DllImport("user32.dll")]
        private static extern IntPtr SetActiveWindow(IntPtr hwnd);

        [DllImport("kernel32.dll")]
        private static extern void Sleep(uint milliseconds);

        [DllImport("user32.dll")]
        private static extern bool EnumWindows(EnumWindowsProc callback, IntPtr lParam);

        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint processId);

        [DllImport("user32.dll")]
        private static extern bool IsWindowVisible(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool IsIconic(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool IsWindow(IntPtr hwnd);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowText(IntPtr hwnd, StringBuilder text, int count);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassName(IntPtr hwnd, StringBuilder text, int count);

        [DllImport("user32.dll")]
        private static extern bool GetWindowRect(IntPtr hwnd, out Rect rect);

        [DllImport("user32.dll")]
        private static extern bool GetClientRect(IntPtr hwnd, out Rect rect);

        [DllImport("user32.dll")]
        private static extern bool ClientToScreen(IntPtr hwnd, ref Point point);

        [DllImport("user32.dll")]
        private static extern uint GetWindowLong(IntPtr hwnd, int index);

        [DllImport("user32.dll")]
        private static extern bool SetForegroundWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool SetCursorPos(int x, int y);

        [DllImport("user32.dll")]
        private static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extraInfo);

        [DllImport("user32.dll")]
        private static extern bool SetWindowPos(IntPtr hwnd, IntPtr insertAfter, int x, int y, int cx, int cy, uint flags);

        [DllImport("user32.dll")]
        private static extern bool ShowWindow(IntPtr hwnd, int command);

        [DllImport("user32.dll")]
        private static extern IntPtr SendMessageTimeout(IntPtr hwnd, uint msg, UIntPtr wParam, IntPtr lParam, uint flags, uint timeout, out UIntPtr result);

        [DllImport("user32.dll")]
        private static extern bool PostMessage(IntPtr hwnd, uint msg, UIntPtr wParam, IntPtr lParam);

        [DllImport("user32.dll")]
        private static extern uint GetSystemMetrics(int index);

        [DllImport("user32.dll")]
        private static extern uint GetDpiForWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern bool SetProcessDpiAwarenessContext(IntPtr value);

        [DllImport("user32.dll")]
        private static extern bool SetProcessDPIAware();

        [DllImport("user32.dll")]
        private static extern uint SendInput(uint count, Input[] inputs, int size);

        public static void EnableDpiAwareness()
        {
            // PER_MONITOR_AWARE_V2 = -4. Fall back for older Windows builds.
            if (!SetProcessDpiAwarenessContext(new IntPtr(-4))) SetProcessDPIAware();
        }

        public static IntPtr[] GetProcessWindows(int processId)
        {
            IntPtr[] found = new IntPtr[0];
            EnumWindows(delegate(IntPtr hwnd, IntPtr unused)
            {
                uint pid;
                GetWindowThreadProcessId(hwnd, out pid);
                if (pid == (uint)processId)
                {
                    IntPtr[] grown = new IntPtr[found.Length + 1];
                    Array.Copy(found, grown, found.Length);
                    found = grown;
                    found[found.Length - 1] = hwnd;
                }
                return true;
            }, IntPtr.Zero);
            return found;
        }

        public static IntPtr FindMainWindow(int processId)
        {
            IntPtr best = IntPtr.Zero;
            long bestArea = 0;
            foreach (IntPtr hwnd in GetProcessWindows(processId))
            {
                if (!IsWindowVisible(hwnd) || IsIconic(hwnd)) continue;
                Rect r;
                if (!GetWindowRect(hwnd, out r)) continue;
                string title = GetText(hwnd);
                if (!title.StartsWith("Nova Player", StringComparison.OrdinalIgnoreCase)) continue;
                long area = (long)r.Width * r.Height;
                if (area > bestArea)
                {
                    best = hwnd;
                    bestArea = area;
                }
            }
            return best;
        }

        public static IntPtr[] FindDialogs(int processId)
        {
            IntPtr[] found = new IntPtr[0];
            IntPtr main = FindMainWindow(processId);
            foreach (IntPtr hwnd in GetProcessWindows(processId))
            {
                if (!IsWindowVisible(hwnd) || hwnd == main) continue;
                string cls = GetClass(hwnd);
                string title = GetText(hwnd);
                if (cls == "#32770" || title.IndexOf("Open media", StringComparison.OrdinalIgnoreCase) >= 0 ||
                    title.IndexOf("Open folder", StringComparison.OrdinalIgnoreCase) >= 0)
                {
                    IntPtr[] grown = new IntPtr[found.Length + 1];
                    Array.Copy(found, grown, found.Length);
                    found = grown;
                    found[found.Length - 1] = hwnd;
                }
            }
            return found;
        }

        public static uint GetPid(IntPtr hwnd)
        {
            uint pid;
            GetWindowThreadProcessId(hwnd, out pid);
            return pid;
        }

        public static string GetText(IntPtr hwnd)
        {
            StringBuilder sb = new StringBuilder(1024);
            GetWindowText(hwnd, sb, sb.Capacity);
            return sb.ToString();
        }

        public static string GetClass(IntPtr hwnd)
        {
            StringBuilder sb = new StringBuilder(256);
            GetClassName(hwnd, sb, sb.Capacity);
            return sb.ToString();
        }

        public static Rect GetRect(IntPtr hwnd)
        {
            Rect r;
            if (!GetWindowRect(hwnd, out r)) throw new InvalidOperationException("GetWindowRect failed for " + hwnd);
            return r;
        }

        public static Rect GetClientRectOnScreen(IntPtr hwnd)
        {
            Rect client;
            if (!GetClientRect(hwnd, out client)) throw new InvalidOperationException("GetClientRect failed");
            Point origin = new Point { X = 0, Y = 0 };
            if (!ClientToScreen(hwnd, ref origin)) throw new InvalidOperationException("ClientToScreen failed");
            client.Left += origin.X;
            client.Top += origin.Y;
            client.Right += origin.X;
            client.Bottom += origin.Y;
            return client;
        }

        public static bool IsVisible(IntPtr hwnd)
        {
            return IsWindow(hwnd) && IsWindowVisible(hwnd) && !IsIconic(hwnd);
        }

        public static bool IsMinimized(IntPtr hwnd)
        {
            return IsWindow(hwnd) && IsIconic(hwnd);
        }

        public static uint GetDpi(IntPtr hwnd)
        {
            uint dpi = GetDpiForWindow(hwnd);
            return dpi == 0 ? 96 : dpi;
        }

        public static IntPtr CurrentForeground()
        {
            return GetForegroundWindow();
        }

        public static bool IsWindowValid(IntPtr hwnd)
        {
            return IsWindow(hwnd);
        }

        // Best-effort focus hand-back at the end of a QA run; never throws.
        public static bool TryForeground(IntPtr hwnd)
        {
            if (!IsWindow(hwnd)) return false;
            SetForegroundWindow(hwnd);
            BringWindowToTop(hwnd);
            return GetForegroundWindow() == hwnd;
        }

        public static void Foreground(IntPtr hwnd)
        {
            if (!IsWindow(hwnd)) throw new InvalidOperationException("Window no longer exists");
            IntPtr current = GetForegroundWindow();
            if (current != hwnd)
            {
                uint targetPid;
                uint targetThread = GetWindowThreadProcessId(hwnd, out targetPid);
                uint foregroundPid;
                uint foregroundThread = GetWindowThreadProcessId(current, out foregroundPid);
                bool attached = foregroundThread != 0 && AttachThreadInput(foregroundThread, targetThread, true);
                if (IsIconic(hwnd)) ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
                BringWindowToTop(hwnd);
                SetActiveWindow(hwnd);
                SwitchToThisWindow(hwnd, true);
                if (attached) AttachThreadInput(foregroundThread, targetThread, false);
            }
            for (int i = 0; i < 12 && GetForegroundWindow() != hwnd; i++) Sleep(50);
            if (GetForegroundWindow() != hwnd)
            {
                // A minimize/restore cycle is the last built-in focus workaround for
                // foreground-lock games; verify before any synthetic input is sent.
                ShowWindow(hwnd, 6); // SW_MINIMIZE
                Sleep(120);
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
                BringWindowToTop(hwnd);
                for (int i = 0; i < 12 && GetForegroundWindow() != hwnd; i++) Sleep(50);
            }
            if (GetForegroundWindow() != hwnd)
                throw new InvalidOperationException("Could not make Nova foreground; refusing to send input to another window. Foreground PID=" + ForegroundPid() + ", Nova PID=" + GetPid(hwnd));
            Sleep(80);
        }

        public static Point CursorPosition()
        {
            Point point;
            if (!GetCursorPos(out point)) throw new InvalidOperationException("GetCursorPos failed");
            return point;
        }

        public static uint ForegroundPid()
        {
            return GetPid(GetForegroundWindow());
        }

        public static void Resize(IntPtr hwnd, int x, int y, int width, int height)
        {
            if (!SetWindowPos(hwnd, IntPtr.Zero, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE))
                throw new InvalidOperationException("SetWindowPos failed");
            Sleep(180);
        }

        public static void Restore(IntPtr hwnd)
        {
            ShowWindow(hwnd, SW_RESTORE);
            Sleep(180);
        }

        public static bool Probe(IntPtr hwnd, uint timeoutMs)
        {
            if (!IsWindow(hwnd)) return false;
            UIntPtr result;
            IntPtr value = SendMessageTimeout(hwnd, WM_NULL, UIntPtr.Zero, IntPtr.Zero,
                SMTO_ABORTIFHUNG | SMTO_ERRORONEXIT, timeoutMs, out result);
            return value != IntPtr.Zero;
        }

        private static Input MouseInputAt(int x, int y, uint flags, uint data)
        {
            int vx = (int)GetSystemMetrics(76);
            int vy = (int)GetSystemMetrics(77);
            int vw = (int)GetSystemMetrics(78);
            int vh = (int)GetSystemMetrics(79);
            Input input = new Input();
            input.type = INPUT_MOUSE;
            input.u.mi.dx = (int)((long)(x - vx) * 65535 / Math.Max(1, vw - 1));
            input.u.mi.dy = (int)((long)(y - vy) * 65535 / Math.Max(1, vh - 1));
            input.u.mi.mouseData = data;
            input.u.mi.dwFlags = flags | MOUSEEVENTF_ABSOLUTE;
            input.u.mi.time = 0;
            input.u.mi.dwExtraInfo = UIntPtr.Zero;
            return input;
        }

        public static void Click(int x, int y, string button, int count)
        {
            if (!SetCursorPos(x, y)) throw new InvalidOperationException("SetCursorPos failed");
            Point actual;
            if (!GetCursorPos(out actual) || Math.Abs(actual.X - x) > 2 || Math.Abs(actual.Y - y) > 2)
                throw new InvalidOperationException("SetCursorPos verification failed: requested " + x + "," + y + ", got " + actual.X + "," + actual.Y);
            Sleep(45);
            uint down;
            uint up;
            if (button == "right") { down = MOUSEEVENTF_RIGHTDOWN; up = MOUSEEVENTF_RIGHTUP; }
            else if (button == "middle") { down = 0x0020; up = 0x0040; }
            else { down = MOUSEEVENTF_LEFTDOWN; up = MOUSEEVENTF_LEFTUP; }
            for (int i = 0; i < count; i++)
            {
                mouse_event(down, 0, 0, 0, UIntPtr.Zero);
                Sleep(35);
                mouse_event(up, 0, 0, 0, UIntPtr.Zero);
                Sleep(55);
            }
        }

        public static void Hover(int x, int y)
        {
            if (!SetCursorPos(x, y)) throw new InvalidOperationException("SetCursorPos failed");
            Sleep(220);
        }

        public static void Drag(int fromX, int fromY, int toX, int toY)
        {
            if (!SetCursorPos(fromX, fromY)) throw new InvalidOperationException("SetCursorPos failed");
            Sleep(60);
            Send(new Input[] { MouseInputAt(fromX, fromY, MOUSEEVENTF_MOVE, 0) });
            Send(new Input[] { MouseInputAt(fromX, fromY, MOUSEEVENTF_LEFTDOWN, 0) });
            int steps = 18;
            for (int i = 1; i <= steps; i++)
            {
                int x = fromX + (toX - fromX) * i / steps;
                int y = fromY + (toY - fromY) * i / steps;
                SetCursorPos(x, y);
                Sleep(25);
            }
            Sleep(120);
            Send(new Input[] { MouseInputAt(toX, toY, MOUSEEVENTF_LEFTUP, 0) });
            Sleep(150);
        }

        public static void Wheel(int x, int y, int delta)
        {
            if (!SetCursorPos(x, y)) throw new InvalidOperationException("SetCursorPos failed");
            Sleep(45);
            Send(new Input[] { MouseInputAt(x, y, MOUSEEVENTF_MOVE, 0) });
            Send(new Input[] { MouseInputAt(x, y, MOUSEEVENTF_WHEEL, unchecked((uint)delta)) });
            Sleep(180);
        }

        private static void Send(Input[] inputs)
        {
            if (inputs == null || inputs.Length == 0) return;
            uint sent = SendInput((uint)inputs.Length, inputs, Marshal.SizeOf(typeof(Input)));
            if (sent != inputs.Length) throw new InvalidOperationException("SendInput sent " + sent + "/" + inputs.Length);
        }

        private static Input VirtualInput(ushort vk, bool down, bool extended)
        {
            Input input = new Input();
            input.type = INPUT_KEYBOARD;
            input.u.ki.wVk = vk;
            input.u.ki.wScan = 0;
            input.u.ki.dwFlags = (down ? 0u : KEYEVENTF_KEYUP) | (extended ? KEYEVENTF_EXTENDEDKEY : 0u);
            input.u.ki.time = 0;
            input.u.ki.dwExtraInfo = UIntPtr.Zero;
            return input;
        }

        public static void Key(ushort vk, bool extended)
        {
            Send(new Input[] { VirtualInput(vk, true, extended) });
            Sleep(35);
            Send(new Input[] { VirtualInput(vk, false, extended) });
            Sleep(90);
        }

        public static void Combo(ushort[] keys, bool[] extended)
        {
            Input[] downs = new Input[keys.Length];
            Input[] ups = new Input[keys.Length];
            for (int i = 0; i < keys.Length; i++)
            {
                bool ext = extended != null && i < extended.Length && extended[i];
                downs[i] = VirtualInput(keys[i], true, ext);
                ups[i] = VirtualInput(keys[i], false, ext);
            }
            for (int i = 0; i < downs.Length; i++)
            {
                Send(new Input[] { downs[i] });
                Sleep(30);
            }
            Sleep(65);
            for (int i = ups.Length - 1; i >= 0; i--)
            {
                Send(new Input[] { ups[i] });
                Sleep(30);
            }
            Sleep(140);
        }

        public static void Text(string text)
        {
            if (text == null) return;
            Input[] inputs = new Input[text.Length * 2];
            int index = 0;
            foreach (char ch in text)
            {
                Input input = new Input();
                input.type = INPUT_KEYBOARD;
                input.u.ki.wVk = 0;
                input.u.ki.wScan = ch;
                input.u.ki.dwFlags = KEYEVENTF_UNICODE;
                input.u.ki.dwExtraInfo = UIntPtr.Zero;
                inputs[index++] = input;
                Input up = input;
                up.u.ki.dwFlags = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;
                inputs[index++] = up;
            }
            Send(inputs);
            Sleep(160);
        }

        public static void Close(IntPtr hwnd)
        {
            if (IsWindow(hwnd)) PostMessage(hwnd, WM_CLOSE, UIntPtr.Zero, IntPtr.Zero);
        }

        public static string Resolution()
        {
            int x = (int)GetSystemMetrics(76); // SM_XVIRTUALSCREEN
            int y = (int)GetSystemMetrics(77); // SM_YVIRTUALSCREEN
            int w = (int)GetSystemMetrics(78); // SM_CXVIRTUALSCREEN
            int h = (int)GetSystemMetrics(79); // SM_CYVIRTUALSCREEN
            return string.Format("{0},{1} {2}x{3}", x, y, w, h);
        }

        public static Shot Capture(IntPtr hwnd, string path)
        {
            return Capture(hwnd, path, null);
        }

        public static Shot Capture(IntPtr hwnd, string path, Rect? crop)
        {
            if (!IsVisible(hwnd)) throw new InvalidOperationException("Cannot screenshot a hidden or minimized window");
            Rect window = GetRect(hwnd);
            int x = window.Left;
            int y = window.Top;
            int width = window.Width;
            int height = window.Height;
            string cropText = "";
            if (crop.HasValue)
            {
                Rect c = crop.Value;
                if (c.Width <= 0 || c.Height <= 0 || c.Left < 0 || c.Top < 0 ||
                    c.Left + c.Width > width || c.Top + c.Height > height)
                {
                    throw new ArgumentOutOfRangeException("crop", "Crop is outside the window");
                }
                x += c.Left;
                y += c.Top;
                width = c.Width;
                height = c.Height;
                cropText = c.ToString();
            }
            using (Bitmap bitmap = new Bitmap(width, height, PixelFormat.Format32bppArgb))
            {
                using (Graphics g = Graphics.FromImage(bitmap))
                {
                    g.CopyFromScreen(x, y, 0, 0, new Size(width, height), CopyPixelOperation.SourceCopy);
                }
                string directory = Path.GetDirectoryName(Path.GetFullPath(path));
                if (!string.IsNullOrEmpty(directory)) Directory.CreateDirectory(directory);
                bitmap.Save(path, ImageFormat.Png);
            }
            return new Shot
            {
                Path = Path.GetFullPath(path),
                Timestamp = DateTime.Now.ToString("o"),
                Resolution = Resolution(),
                WindowRect = window.ToString(),
                Width = width,
                Height = height,
                Crop = cropText
            };
        }

        public static double Difference(string first, string second, int tolerance)
        {
            using (Bitmap a = new Bitmap(first))
            using (Bitmap b = new Bitmap(second))
            {
                if (a.Width != b.Width || a.Height != b.Height) return 1.0;
                long changed = 0;
                long total = (long)a.Width * a.Height;
                for (int y = 0; y < a.Height; y++)
                {
                    for (int x = 0; x < a.Width; x++)
                    {
                        Color ca = a.GetPixel(x, y);
                        Color cb = b.GetPixel(x, y);
                        if (Math.Abs((int)ca.R - cb.R) > tolerance ||
                            Math.Abs((int)ca.G - cb.G) > tolerance ||
                            Math.Abs((int)ca.B - cb.B) > tolerance) changed++;
                    }
                }
                return (double)changed / total;
            }
        }

        public static int CountColor(string path, int x, int y, int width, int height, int red, int green, int blue, int tolerance)
        {
            using (Bitmap bitmap = new Bitmap(path))
            {
                if (x < 0 || y < 0 || width <= 0 || height <= 0 || x + width > bitmap.Width || y + height > bitmap.Height)
                    throw new ArgumentOutOfRangeException("region");
                int count = 0;
                for (int yy = y; yy < y + height; yy++)
                {
                    for (int xx = x; xx < x + width; xx++)
                    {
                        Color c = bitmap.GetPixel(xx, yy);
                        if (Math.Abs((int)c.R - red) <= tolerance && Math.Abs((int)c.G - green) <= tolerance &&
                            Math.Abs((int)c.B - blue) <= tolerance) count++;
                    }
                }
                return count;
            }
        }
    }
}
