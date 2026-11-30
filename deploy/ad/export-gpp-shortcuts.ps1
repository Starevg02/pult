# Ярлыки папок из GPO (Group Policy Preferences → Ярлыки) в CSV для импорта ресурсов Pult
# («Настройки → Ресурсы доступа → Импорт папок»). Только читает Shortcuts.xml из SYSVOL — ничего не меняет.
# Ярлык попадает в CSV, если ведёт на сетевую папку (\\сервер\…) и нацелен на группу (Item-level targeting).
#
#   powershell -ExecutionPolicy Bypass -File deploy\ad\export-gpp-shortcuts.ps1 -GpoName "Ярлыки папок" -Out .\folders.csv
#   powershell -ExecutionPolicy Bypass -File deploy\ad\export-gpp-shortcuts.ps1 -GpoGuid 31B2F340-016D-11D2-945F-00C04FB984F9
[CmdletBinding(DefaultParameterSetName = "Name")]
param(
    # Имя GPO (нужен модуль GroupPolicy) или её GUID.
    [Parameter(Mandatory, ParameterSetName = "Name")][string]$GpoName,
    [Parameter(Mandatory, ParameterSetName = "Guid")][guid]$GpoGuid,
    # DNS-имя домена; пусто — домен текущего пользователя.
    [string]$Domain = $env:USERDNSDOMAIN,
    # Куда записать CSV (UTF-8, разделитель «;»); пусто — вывести на экран.
    [string]$Out
)
$ErrorActionPreference = "Stop"
if (-not $Domain) { throw "Не удалось определить домен — укажите -Domain corp.local" }

if ($PSCmdlet.ParameterSetName -eq "Name") {
    Import-Module GroupPolicy
    $GpoGuid = (Get-GPO -Name $GpoName -Domain $Domain).Id
}

$root = "\\$Domain\SYSVOL\$Domain\Policies\{$GpoGuid}"
if (-not (Test-Path -LiteralPath $root)) { throw "Нет папки политики: $root" }
$files = @("User", "Machine") |
    ForEach-Object { Join-Path $root "$_\Preferences\Shortcuts\Shortcuts.xml" } |
    Where-Object { Test-Path -LiteralPath $_ }
if (-not $files) { throw "В политике нет ярлыков (Preferences\Shortcuts\Shortcuts.xml)." }

# Ячейка, начинающаяся с = + - @, — через апостроф: Excel не примет её за формулу (Pult при импорте его снимает).
function Protect-Cell([string]$v) {
    if ($v -match '^[=+\-@]') { return "'" + $v }
    return $v
}

$rows = foreach ($f in $files) {
    $xml = New-Object System.Xml.XmlDocument
    $xml.XmlResolver = $null
    $xml.Load($f)
    foreach ($s in $xml.SelectNodes("//Shortcut")) {
        $p = $s.SelectSingleNode("Properties")
        if (-not $p) { continue }
        # Удаление ярлыка (action="D") — не ресурс.
        if ($p.GetAttribute("action") -eq "D") { continue }
        $path = $p.GetAttribute("targetPath").Trim()
        if (-not $path.StartsWith("\\")) { continue }
        $name = $s.GetAttribute("name").Trim()
        if (-not $name) { $name = Split-Path -Leaf $p.GetAttribute("shortcutPath") }
        # Группы нацеливания: без отрицания (not="1" — «не входит в группу»).
        $groups = @($s.SelectNodes(".//Filters//FilterGroup") |
            Where-Object { $_.GetAttribute("not") -ne "1" } |
            ForEach-Object { $_.GetAttribute("name").Trim() } |
            Where-Object { $_ } | Select-Object -Unique)
        if ($groups.Count -eq 0) {
            Write-Warning "Без группы, пропущен: $name ($path)"
            continue
        }
        if ($groups.Count -gt 1) {
            Write-Warning "Несколько групп у «$name» — в CSV первая ($($groups[0])), остальные: $($groups[1..($groups.Count - 1)] -join ', ')"
        }
        [pscustomobject]@{ name = (Protect-Cell $name); path = (Protect-Cell $path); group = (Protect-Cell $groups[0]) }
    }
}

$rows = @($rows | Sort-Object name, path -Unique)
if ($Out) {
    $rows | Export-Csv -LiteralPath $Out -Delimiter ';' -NoTypeInformation -Encoding UTF8
    Write-Host "Записано ярлыков: $($rows.Count) → $Out"
} else {
    $rows | ConvertTo-Csv -Delimiter ';' -NoTypeInformation
}
