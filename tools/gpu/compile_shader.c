// SPDX-License-Identifier: LGPL-2.1-or-later
// Build-time helper. No D3D compiler is loaded by the filter at run time.
#define COBJMACROS
#include <windows.h>
#include <d3dcompiler.h>
#include <stdio.h>

static int compile(const char *name, const char *mode)
{
    ID3DBlob *code = NULL, *diagnostic = NULL;
    const D3D_SHADER_MACRO macros[] = {{"XIV_MODE", mode}, {NULL, NULL}};
    HRESULT hr = D3DCompileFromFile(L"xiv_nv12.hlsl", macros, NULL, "main", "cs_5_0",
                                    D3DCOMPILE_OPTIMIZATION_LEVEL3, 0, &code, &diagnostic);
    if (diagnostic) {
        fputs(ID3D10Blob_GetBufferPointer(diagnostic), stderr);
        ID3D10Blob_Release(diagnostic);
    }
    if (FAILED(hr)) {
        fprintf(stderr, "D3DCompileFromFile failed: %08lx\n", hr);
        return 1;
    }
    const unsigned char *data = ID3D10Blob_GetBufferPointer(code);
    size_t size = ID3D10Blob_GetBufferSize(code);
    printf("static const unsigned char %s[] = {\n", name);
    for (size_t i = 0; i < size; i++)
        printf("0x%02x,%s", data[i], (i + 1) % 16 ? "" : "\n");
    puts("\n};");
    ID3D10Blob_Release(code);
    return fflush(stdout) == EOF;
}

int main(void)
{
    return compile("xiv_amf", "0") || compile("xiv_nvenc", "1") || compile("xiv_hybrid", "2");
}
