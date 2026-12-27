param(
    [Parameter(Position = 0)]
    [ValidateSet("check", "test", "build", "clippy", "fmt", "help")]
    [string]$Command = "check",

    [ValidateSet("debug", "release", "release-test")]
    [string]$Profile = "debug",

    [switch]$Fix
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

Push-Location $PSScriptRoot
try {
    function Invoke-Step {
        param(
            [string]$Title,
            [scriptblock]$Action
        )
        Write-Host "==> $Title" -ForegroundColor Cyan
        & $Action
        if ($LASTEXITCODE -ne 0) {
            throw "Step failed ($Title) with exit code $LASTEXITCODE"
        }
    }

    function Test-UiStoreIsolation {
        foreach ($crate in @("ff-ui-core", "ff-ui-win32", "ff-ui")) {
            $tree = cargo tree -p $crate -e normal --prefix none
            if ($LASTEXITCODE -ne 0) {
                throw "cargo tree failed for $crate"
            }
            if ($tree | Select-String -Pattern '(^|\s)ff-indexstore(\s|$)' -Quiet) {
                throw "Architectural violation: $crate must NEVER depend on ff-indexstore"
            }
        }
        Write-Host "    UI/store isolation verified (ff-ui-core, ff-ui-win32, ff-ui do not depend on ff-indexstore)." -ForegroundColor Green
    }

    function Test-ForbidUnsafeMarkers {
        $required = @(
            "crates/ff-ntfs-parser/src/lib.rs",
            "crates/ff-ui-core/src/lib.rs"
        )
        foreach ($relPath in $required) {
            $full = Join-Path $PSScriptRoot $relPath
            $content = Get-Content -Raw -Path $full
            if ($content -notmatch '#!\[forbid\(unsafe_code\)\]') {
                throw "Security invariant violation: $relPath must declare #![forbid(unsafe_code)]"
            }
        }
        Write-Host "    #![forbid(unsafe_code)] verified on ff-ntfs-parser and ff-ui-core." -ForegroundColor Green
    }

    switch ($Command) {
        "help" {
            Write-Host "FastFiles-rs developer helper"
            Write-Host "  .\dev.ps1 check [-Profile debug|release|release-test]"
            Write-Host "  .\dev.ps1 fmt [-Fix]"
            Write-Host "  .\dev.ps1 clippy"
            Write-Host "  .\dev.ps1 test"
            Write-Host "  .\dev.ps1 build [-Profile debug|release|release-test]"
        }
        "fmt" {
            if ($Fix) {
                Invoke-Step "cargo fmt --all" { cargo fmt --all }
            } else {
                Invoke-Step "cargo fmt --all -- --check" { cargo fmt --all -- --check }
            }
        }
        "clippy" {
            Invoke-Step "cargo clippy --workspace --all-targets -- -D warnings" {
                cargo clippy --workspace --all-targets -- -D warnings
            }
        }
        "test" {
            Invoke-Step "cargo test --workspace" {
                cargo test --workspace
            }
        }
        "build" {
            switch ($Profile) {
                "debug" {
                    Invoke-Step "cargo build --workspace" { cargo build --workspace }
                }
                "release" {
                    Invoke-Step "cargo build --workspace --release" { cargo build --workspace --release }
                }
                "release-test" {
                    Invoke-Step "cargo build --workspace --profile release-test --features ff-setup/release-test" {
                        cargo build --workspace --profile release-test --features ff-setup/release-test
                    }
                }
            }
        }
        "check" {
            Invoke-Step "Verify UI/store isolation via cargo tree" { Test-UiStoreIsolation }
            Invoke-Step "Verify #![forbid(unsafe_code)] crate markers" { Test-ForbidUnsafeMarkers }
            Invoke-Step "cargo fmt --all -- --check" { cargo fmt --all -- --check }
            Invoke-Step "cargo clippy --workspace --all-targets -- -D warnings" {
                cargo clippy --workspace --all-targets -- -D warnings
            }
            Invoke-Step "git diff --check" {
                git diff --check
            }
        }
    }
}
finally {
    Pop-Location
}
