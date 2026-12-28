# Prints what another program, such as Narrator, finds in the window with this handle: its
# control view through Windows UI Automation. One line for each part: kind, tab, name.
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$window = [Windows.Automation.AutomationElement]::FromHandle([IntPtr][long]$env:MULTI_STREAMS_TEST_WINDOW)
$all = [Windows.Automation.Condition]::TrueCondition
# The first question only makes the window begin to keep the tree.
for ($try = 0; $try -lt 20; $try++) {
    $parts = $window.FindAll([Windows.Automation.TreeScope]::Descendants, $all)
    if ($parts.Count -gt 10) { break }
    Start-Sleep -Milliseconds 100
}
foreach ($part in $parts) {
    try { "{0}`t{1}" -f $part.Current.ControlType.ProgrammaticName, $part.Current.Name } catch {}
}
