function Write-Log {
    param(
        [Parameter(Mandatory=$true)]
        [string]$LogFile,

        [Parameter(Mandatory=$true)]
        [string]$Message
    )

    $timestamp = Get-Date -Format 'yyyy-MM-dd HH:mm:ss'
    "$timestamp`t$Message" | Tee-Object -FilePath $LogFile -Append
    Write-Host "$timestamp`t$Message"
}

function Add-ToEnvPath {
    param (
        [string]$NewPath
    )

    # Get the current PATH environment variable
    $envPath = [Environment]::GetEnvironmentVariable("PATH", "Machine")

    # Append the new path to the existing PATH
    $newPath = "$envPath;$NewPath"

    # Set the updated PATH environment variable
    [Environment]::SetEnvironmentVariable("PATH", $newPath, "Machine")

    # Fetch updates from the shell
    $env:PATH += ";${newPath}"
}

# =============================================================================
# Tools Config Helpers
# =============================================================================

function Get-Tools {
    param(
        [string]$toolsConfigJson
    )
    $toolsList = $toolsConfigJson | ConvertFrom-Json
    return $toolsList
}

function Get-ToolDetails {
    param(
        $toolsList,
        [string]$toolName
    )
    if ($toolsList.PSObject.Properties.Name -contains $toolName) {
        return $toolsList.$toolName
    } else {
        Write-Host "Tool '$toolName' not found in config."
        return $null
    }
}

function Invoke-DownloadFileFromAvailableMirrors {
    param (
        [string[]]$mirrorUrls,
        [string]$sha256,
        [string]$outfile
    )
    if ($sha256 -notmatch '^[0-9a-fA-F]{64}$') {
        Write-Host "Refusing to download ${outfile}: tools_config.json has no SHA-256 for it."
        return $false
    }

    foreach ($url in $mirrorUrls) {
        $partial = "$outfile.$([guid]::NewGuid().ToString('N')).partial"
        try {
            if (Invoke-DownloadFile -url $url -outfile $partial) {
                $actual = (Get-FileHash -LiteralPath $partial -Algorithm SHA256 -ErrorAction Stop).Hash
                if ($actual -eq $sha256) {
                    Move-Item -LiteralPath $partial -Destination $outfile -Force -ErrorAction Stop
                    Write-Host "Downloaded using $url"
                    return $true
                }
                Write-Host "Rejected the file from ${url}: SHA-256 is $actual, expected $sha256."
            }
        } catch {
            Write-Host "Error downloading from ${url}: $($_.Exception.Message)"
        } finally {
            Remove-Item -LiteralPath $partial -Force -ErrorAction SilentlyContinue
        }
    }

    Write-Host "Downloading from the provided mirrors failed. Please check and update the mirrors."
    return $false
}

# Installs one executable out of a verified .zip release.

function Invoke-DownloadFile {
    param (
        [string]$url,
        [string]$outfile
    )
    $ProgressPreference = "SilentlyContinue"
    $retryCount = 0
    $maxRetries = 3
    $sleepSeconds = 2
    $userAgent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36"

    $directory = Split-Path -Path $outfile -Parent
    if ($directory -and -Not (Test-Path -Path $directory)) {
        New-Item -Path $directory -ItemType Directory -Force | Out-Null
    }

    while ($retryCount -lt $maxRetries) {
        try {
            Invoke-RestMethod -Uri $url -OutFile $outfile -Headers @{"User-Agent" = $userAgent} -ErrorAction Stop
            Write-Host "Download successful: $outfile"
            return $true
        } catch {
            $retryCount++
            Write-Host "Attempt $retryCount of $maxRetries failed: $($_.Exception.Message)"
            Start-Sleep -Seconds $sleepSeconds
            $sleepSeconds = [Math]::Min($sleepSeconds * 2, 10)
        }
    }
    return $false
}

# =============================================================================
# Scheduled Task Helpers
# =============================================================================

function Register-LogonTask {
    param(

        [parameter(Mandatory = $true, ValueFromPipelineByPropertyName = $true, HelpMessage = "Name of the scheduled task")]
        [string]
        $TaskName,

        [parameter(Mandatory = $true, ValueFromPipelineByPropertyName = $true, HelpMessage = "Path to the .py script")]
        [string]
        $ScriptPath,

        [parameter(Mandatory = $false, ValueFromPipelineByPropertyName = $true, HelpMessage = "Arguments to the .py script")]
        [string]
        $Arguments = "",

        [parameter(Mandatory = $false, ValueFromPipelineByPropertyName = $true, HelpMessage = "Local Account username")]
        [string]
        $LocalUser,

        [parameter(Mandatory = $false, ValueFromPipelineByPropertyName = $true, HelpMessage = "Local Account password")]
        [string]
        $LocalPassword,

        [parameter(Mandatory = $false, ValueFromPipelineByPropertyName = $true, HelpMessage = "Whether to execute the command as SYSTEM")]
        [switch]
        $AsSystem = $false,

        [parameter(Mandatory = $false, ValueFromPipelineByPropertyName = $true, HelpMessage = "logging file")]
        [string]
        $LogFilePath
    )

    $scriptDirectory = Split-Path $ScriptPath

    $taskActionArgument = "-ExecutionPolicy Bypass -windowstyle hidden -Command `"try { . '$ScriptPath' $Arguments } catch { Write `$_.Exception.Message | Out-File $($TaskName)_Log.txt } finally { } `""
    $taskAction = New-ScheduledTaskAction -Execute "$PSHome\powershell.exe" -Argument $taskActionArgument -WorkingDirectory $scriptDirectory

    $params = @{
        Force    = $True
        Action   = $taskAction
        RunLevel = "Highest"
        TaskName = $TaskName
    }

    $taskTrigger = New-ScheduledTaskTrigger -AtLogOn
    $params.Add("Trigger", $taskTrigger)

    if ($AsSystem) {
        $params.Add("User", "NT AUTHORITY\SYSTEM")
    }
    else {
        $params.Add("User", $LocalUser)
        if ($LocalPassword) {
            $params.Add("Password", $LocalPassword)
        }
    }

    Write-Host "Registering scheduled task '$TaskName' to run 'powershell.exe $taskActionArgument'..."
    Register-ScheduledTask @params
}
