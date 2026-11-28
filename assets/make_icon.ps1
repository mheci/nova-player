# Reproducible Nova icon: dark rounded tile + accent play mark.
# Windows PowerShell 5.1 or PowerShell 7 on Windows. No NuGet, no network.
#   pwsh -NoProfile -File assets\make_icon.ps1
# Outputs: nova.ico (16/32/48/256 PNG-compressed entries), nova.png (512), nova.rgba (256 raw RGBA for egui).
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$OutDir = $PSScriptRoot
$Accent = [System.Drawing.Color]::FromArgb(0, 120, 212)   # #0078D4
$Tile = [System.Drawing.Color]::FromArgb(18, 21, 27)     # near-black slate
$Edge = [System.Drawing.Color]::FromArgb(150, 0, 120, 212)

function New-RoundedTile([int]$width, [single]$margin, [single]$radius) {
    $path = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $d = $radius * 2.0
    $far = $width - $margin - $d
    $path.AddArc($margin, $margin, $d, $d, 180, 90)
    $path.AddArc($far, $margin, $d, $d, 270, 90)
    $path.AddArc($far, $far, $d, $d, 0, 90)
    $path.AddArc($margin, $far, $d, $d, 90, 90)
    $path.CloseFigure()
    return $path
}

function New-IconBitmap([int]$size) {
    # Supersample so the 16px entry stays clean without hand-tuned hinting.
    $ss = if ($size -le 256) { 4 } else { 2 }
    $s = $size * $ss
    $big = [System.Drawing.Bitmap]::new($s, $s, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($big)
    try {
        $g.Clear([System.Drawing.Color]::Transparent)
        $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::HighQuality
        $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality

        $path = New-RoundedTile -width $s -margin ($s * 0.045) -radius ($s * 0.22)
        try {
            $brush = [System.Drawing.SolidBrush]::new($Tile)
            try { $g.FillPath($brush, $path) } finally { $brush.Dispose() }
            $pen = [System.Drawing.Pen]::new($Edge, [single]$s * 0.008)
            try { $g.DrawPath($pen, $path) } finally { $pen.Dispose() }
        } finally { $path.Dispose() }

        # Right-pointing play triangle, optically centred (shifted left of centre).
        $pts = @(
            [System.Drawing.PointF]::new([single]$s * 0.365, [single]$s * 0.295),
            [System.Drawing.PointF]::new([single]$s * 0.725, [single]$s * 0.500),
            [System.Drawing.PointF]::new([single]$s * 0.365, [single]$s * 0.705)
        )
        $fill = [System.Drawing.SolidBrush]::new($Accent)
        try { $g.FillPolygon($fill, $pts) } finally { $fill.Dispose() }

        # One narrow highlight along the leading edge: depth without a gradient.
        $hi = [System.Drawing.Color]::FromArgb(110, 190, 225, 250)
        $hpts = @(
            [System.Drawing.PointF]::new([single]$s * 0.382, [single]$s * 0.320),
            [System.Drawing.PointF]::new([single]$s * 0.425, [single]$s * 0.345),
            [System.Drawing.PointF]::new([single]$s * 0.425, [single]$s * 0.655),
            [System.Drawing.PointF]::new([single]$s * 0.382, [single]$s * 0.680)
        )
        $hibrush = [System.Drawing.SolidBrush]::new($hi)
        try { $g.FillPolygon($hibrush, $hpts) } finally { $hibrush.Dispose() }
    } finally { $g.Dispose() }

    if ($ss -eq 1) { return $big }
    $small = [System.Drawing.Bitmap]::new($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g2 = [System.Drawing.Graphics]::FromImage($small)
    try {
        $g2.Clear([System.Drawing.Color]::Transparent)
        $g2.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
        $g2.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
        $g2.DrawImage($big, [System.Drawing.Rectangle]::new(0, 0, $size, $size))
    } finally { $g2.Dispose(); $big.Dispose() }
    return $small
}

function ConvertTo-Png([System.Drawing.Bitmap]$bmp) {
    $ms = [System.IO.MemoryStream]::new()
    try { $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png); return $ms.ToArray() }
    finally { $ms.Dispose() }
}

function ConvertTo-Rgba([System.Drawing.Bitmap]$bmp) {
    $w = $bmp.Width; $h = $bmp.Height
    $rect = [System.Drawing.Rectangle]::new(0, 0, $w, $h)
    $data = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $buf = [byte[]]::new($data.Stride * $h)
    try {
        [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $buf, 0, $buf.Length)
    } finally { $bmp.UnlockBits($data) }
    $rgba = [byte[]]::new($w * $h * 4)
    for ($y = 0; $y -lt $h; $y++) {
        for ($x = 0; $x -lt $w; $x++) {
            $src = $y * $data.Stride + $x * 4
            $dst = ($y * $w + $x) * 4
            $a = $buf[$src + 3]
            # GDI+ edges may be premultiplied; egui wants straight alpha.
            $r = $buf[$src + 2]; $g = $buf[$src + 1]; $b = $buf[$src]
            if ($a -gt 0 -and $a -lt 255) {
                $f = 255.0 / $a
                $r = [math]::Min(255, [int]($r * $f))
                $g = [math]::Min(255, [int]($g * $f))
                $b = [math]::Min(255, [int]($b * $f))
            }
            $rgba[$dst] = [byte]$r; $rgba[$dst + 1] = [byte]$g
            $rgba[$dst + 2] = [byte]$b; $rgba[$dst + 3] = [byte]$a
        }
    }
    return $rgba
}

$sizes = @(16, 32, 48, 256)
# Generic List keeps each PNG as one byte[]; `+= ,()` would unroll it into Object[].
$pngs = [System.Collections.Generic.List[byte[]]]::new()
foreach ($size in $sizes) {
    $bmp = New-IconBitmap -size $size
    try { $pngs.Add([byte[]](ConvertTo-Png $bmp)) } finally { $bmp.Dispose() }
}

# Vista+ ICO entries may hold PNG payloads; this keeps one source of truth.
$ms = [System.IO.MemoryStream]::new()
$bw = [System.IO.BinaryWriter]::new($ms)
try {
    $bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$sizes.Count)
    $offset = 6 + 16 * $sizes.Count
    for ($i = 0; $i -lt $sizes.Count; $i++) {
        $dim = if ($sizes[$i] -eq 256) { [byte]0 } else { [byte]$sizes[$i] }
        $bw.Write($dim); $bw.Write($dim)
        $bw.Write([byte]0); $bw.Write([byte]0)
        $bw.Write([uint16]1); $bw.Write([uint16]32)
        $bw.Write([uint32]$pngs[$i].Length); $bw.Write([uint32]$offset)
        $offset += $pngs[$i].Length
    }
    foreach ($png in $pngs) { $bw.Write($png) }
    $bw.Flush()
    [System.IO.File]::WriteAllBytes((Join-Path $OutDir 'nova.ico'), $ms.ToArray())
} finally { $bw.Dispose(); $ms.Dispose() }

$png512 = New-IconBitmap -size 512
try {
    [System.IO.File]::WriteAllBytes((Join-Path $OutDir 'nova.png'), (ConvertTo-Png $png512))
    # 256 straight-alpha RGBA matches IconData for the documented one-line integration.
    $raw = New-IconBitmap -size 256
    try { [System.IO.File]::WriteAllBytes((Join-Path $OutDir 'nova.rgba'), [byte[]](ConvertTo-Rgba $raw)) }
    finally { $raw.Dispose() }
} finally { $png512.Dispose() }

Get-ChildItem -Path $OutDir -Filter 'nova.*' | Select-Object Name, Length | Format-Table -AutoSize
