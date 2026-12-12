# Draws test pictures for the vision suite from a JSON description (see suite-vision.mjs).
# ASCII only: Windows PowerShell 5.1 reads scripts without BOM in the ANSI codepage.
param([string]$Spec, [string]$OutDir)

Add-Type -AssemblyName System.Drawing
$images = Get-Content -Raw -Encoding UTF8 $Spec | ConvertFrom-Json

foreach ($img in $images) {
    $bmp = New-Object System.Drawing.Bitmap([int]$img.width, [int]$img.height)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAlias
    $g.Clear([System.Drawing.ColorTranslator]::FromHtml($img.background))
    foreach ($it in $img.items) {
        $color = [System.Drawing.ColorTranslator]::FromHtml($it.color)
        if ($it.type -eq 'text') {
            $style = [System.Drawing.FontStyle]::Regular
            if ($it.bold) { $style = [System.Drawing.FontStyle]::Bold }
            $font = New-Object System.Drawing.Font([string]$it.font, [single]$it.size, $style, [System.Drawing.GraphicsUnit]::Pixel)
            $brush = New-Object System.Drawing.SolidBrush($color)
            if ($it.angle) {
                $state = $g.Save()
                $g.TranslateTransform([single]$it.x, [single]$it.y)
                $g.RotateTransform([single]$it.angle)
                $g.DrawString([string]$it.text, $font, $brush, [single]0, [single]0)
                $g.Restore($state)
            } else {
                $g.DrawString([string]$it.text, $font, $brush, [single]$it.x, [single]$it.y)
            }
            $font.Dispose()
            $brush.Dispose()
        } elseif ($it.type -eq 'fill') {
            $brush = New-Object System.Drawing.SolidBrush($color)
            $g.FillRectangle($brush, [single]$it.x, [single]$it.y, [single]$it.w, [single]$it.h)
            $brush.Dispose()
        } else {
            $pen = New-Object System.Drawing.Pen($color, [single]$it.stroke)
            if ($it.type -eq 'rect') { $g.DrawRectangle($pen, [single]$it.x, [single]$it.y, [single]$it.w, [single]$it.h) }
            elseif ($it.type -eq 'ellipse') { $g.DrawEllipse($pen, [single]$it.x, [single]$it.y, [single]$it.w, [single]$it.h) }
            elseif ($it.type -eq 'line') { $g.DrawLine($pen, [single]$it.x, [single]$it.y, [single]$it.x2, [single]$it.y2) }
            $pen.Dispose()
        }
    }
    $g.Dispose()
    $bmp.Save((Join-Path $OutDir $img.file), [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Output $img.file
}
