@echo off
setlocal
chcp 65001 >nul
if not exist "%~dp0..\xivReplay.exe" (
    echo Запусти проверку из папки tools установленного xivReplay.
    pause
    exit /b 1
)
echo Сравниваю два режима NVENC на тестовом видео. Экран и звук не захватываются.
echo Пока идёт тест, видеокарта будет занята.
echo.
"%~dp0..\xivReplay.exe" --nvenc-test
set "status=%errorlevel%"
set "report=%LOCALAPPDATA%\xivReplay\nvenc-test.txt"
if exist "%report%" (
    type "%report%"
    echo.
    echo Отчёт сохранён в "%report%"
) else (
    echo Не удалось создать отчёт.
)
echo.
pause
exit /b %status%
