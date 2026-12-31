@echo off
start "" /d "%~dp0..\.." /b /wait /belownormal node --import tsx --test --test-concurrency=1 --test-timeout=90000 ^
    --test-name-pattern="^Node: " ^
    packages/acp/test/pi-commands.test.ts packages/acp/test/pi-network.test.ts
exit /b %errorlevel%
