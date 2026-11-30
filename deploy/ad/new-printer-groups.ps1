# Группы принтеров PRN-… в AD по выгрузке Pult («Настройки → Принтеры и группы → Выгрузить CSV»).
# Только создаёт недостающие группы в указанной OU: ничего не удаляет и не меняет.
# По умолчанию — предпросмотр: что есть и что будет создано. Создаёт только с -Apply
# (с -Apply -WhatIf — снова только показывает).
#
#   powershell -ExecutionPolicy Bypass -File deploy\ad\new-printer-groups.ps1 -Csv .\pult-printers.csv -OU "OU=Printers,OU=Groups,DC=corp,DC=local"
#   powershell -ExecutionPolicy Bypass -File deploy\ad\new-printer-groups.ps1 -Csv .\pult-printers.csv -OU "OU=Printers,OU=Groups,DC=corp,DC=local" -Apply -Admin CORP\admin
[CmdletBinding(SupportsShouldProcess)]
param(
    # Выгрузка Pult: столбцы room;model;ip;mac;queue;group;group_dn;name;site.
    [Parameter(Mandatory)][string]$Csv,
    # OU, где создаются группы (DN).
    [Parameter(Mandatory)][string]$OU,
    # Создать недостающие группы (без ключа — только предпросмотр).
    [switch]$Apply,
    # Учётка с правом создавать группы в OU (DOMAIN\user); пароль спросит окно Windows. Пусто — текущая.
    [string]$Admin,
    # Контроллер домена; пусто — любой.
    [string]$Server,
    [ValidateSet("Global", "DomainLocal", "Universal")][string]$Scope = "Global"
)
$ErrorActionPreference = "Stop"
Import-Module ActiveDirectory

# Имя группы: только PRN- и латиница, цифры, дефис — такие имена безопасно подставлять в фильтр.
$NamePattern = '^PRN-[A-Za-z0-9-]{1,60}$'

$ad = @{}
if ($Admin) { $ad.Credential = Get-Credential -UserName $Admin -Message "Учётка для создания групп принтеров" }
if ($Server) { $ad.Server = $Server }

if (-not (Test-Path -LiteralPath $Csv)) { throw "Нет файла: $Csv" }
$rows = Import-Csv -LiteralPath $Csv -Delimiter ';' -Encoding UTF8
if (-not $rows) { throw "В файле нет строк: $Csv" }
if (-not ($rows[0].PSObject.Properties.Name -contains 'group')) { throw "Нет столбца group — нужен CSV из Pult." }

# OU должна существовать: опечатка в DN не должна молча создавать группы не там.
try {
    $null = Get-ADOrganizationalUnit -Identity $OU @ad
} catch {
    throw "OU не найдена: $OU"
}

# Ячейки выгрузки защищены от формул апострофом — снимаем его.
function Get-Cell([object]$row, [string]$name) {
    $v = [string]$row.$name
    if ($v.StartsWith("'")) { $v = $v.Substring(1) }
    return $v.Trim()
}

$seen = @{}
$report = foreach ($r in $rows) {
    $group = Get-Cell $r 'group'
    $queue = Get-Cell $r 'queue'
    $room = Get-Cell $r 'room'
    $model = Get-Cell $r 'model'
    if (-not $group) { continue }
    if ($seen.ContainsKey($group.ToLowerInvariant())) { continue }
    $seen[$group.ToLowerInvariant()] = $true

    if ($group -notmatch $NamePattern) {
        [pscustomobject]@{ Group = $group; Status = "пропущена: имя не PRN-…"; DN = "" }
        continue
    }
    $existing = Get-ADGroup -Filter "SamAccountName -eq '$group'" @ad
    if ($existing) {
        [pscustomobject]@{ Group = $group; Status = "есть"; DN = $existing.DistinguishedName }
        continue
    }
    $dn = "CN=$group,$OU"
    if (-not $Apply) {
        [pscustomobject]@{ Group = $group; Status = "будет создана"; DN = $dn }
        continue
    }
    $desc = (@("Принтер", $queue, $room, $model) | Where-Object { $_ }) -join " "
    if ($desc.Length -gt 1000) { $desc = $desc.Substring(0, 1000) }
    if ($PSCmdlet.ShouldProcess($dn, "Создать группу")) {
        New-ADGroup -Name $group -SamAccountName $group -Path $OU -GroupScope $Scope -GroupCategory Security `
            -Description $desc @ad
        [pscustomobject]@{ Group = $group; Status = "создана"; DN = $dn }
    } else {
        [pscustomobject]@{ Group = $group; Status = "будет создана"; DN = $dn }
    }
}

$report | Format-Table -AutoSize
$new = @($report | Where-Object { $_.Status -eq "будет создана" }).Count
$made = @($report | Where-Object { $_.Status -eq "создана" }).Count
if ($Apply) {
    Write-Host "Создано групп: $made."
} else {
    Write-Host "Предпросмотр: будет создано групп — $new. Чтобы создать, запустите с -Apply."
}
Write-Host "DN созданных групп впишите в карточки принтеров (поле «Группа AD») и в ресурсы «Принтер» запросов доступа."
