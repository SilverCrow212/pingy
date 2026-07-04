# One-shot HTTPS responder for the pingy-core TLS tests — the PowerShell
# twin of the C# HttpServiceCheckTests fixture: an in-memory self-signed
# cert (never touches a cert store) fronting an SslStream that answers one
# connection with "HTTP/1.1 200 OK" and exits. Runs on Windows PowerShell
# 5.1 / .NET 4.8, so it negotiates TLS 1.2 with schannel defaults.
#
# Protocol with the test: prints "PORT <n>" on stdout once listening.
# A client that rejects the cert aborts the handshake mid-flight; the
# resulting exception is swallowed and the server still exits cleanly.

$ErrorActionPreference = 'Stop'

# Self-signed CN=localhost with SANs for localhost + 127.0.0.1, valid ±1 day.
$rsa = [System.Security.Cryptography.RSA]::Create(2048)
$req = New-Object System.Security.Cryptography.X509Certificates.CertificateRequest(
    'CN=localhost', $rsa,
    [System.Security.Cryptography.HashAlgorithmName]::SHA256,
    [System.Security.Cryptography.RSASignaturePadding]::Pkcs1)
$san = New-Object System.Security.Cryptography.X509Certificates.SubjectAlternativeNameBuilder
$san.AddDnsName('localhost')
$san.AddIpAddress([System.Net.IPAddress]::Loopback)
$req.CertificateExtensions.Add($san.Build())
$eku = New-Object System.Security.Cryptography.OidCollection
$null = $eku.Add((New-Object System.Security.Cryptography.Oid '1.3.6.1.5.5.7.3.1'))  # serverAuth
$req.CertificateExtensions.Add((New-Object System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension $eku, $false))
$ephemeral = $req.CreateSelfSigned([DateTimeOffset]::Now.AddDays(-1), [DateTimeOffset]::Now.AddDays(1))
# Re-import via PFX so schannel can use the private key (same trick as the C# test).
$cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2(
    $ephemeral.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Pfx), '',
    [System.Security.Cryptography.X509Certificates.X509KeyStorageFlags]::Exportable)

$listener = New-Object System.Net.Sockets.TcpListener([System.Net.IPAddress]::Loopback, 0)
$listener.Start()
[Console]::Out.WriteLine('PORT ' + $listener.LocalEndpoint.Port)
[Console]::Out.Flush()

$client = $null
try {
    $client = $listener.AcceptTcpClient()
    $ssl = New-Object System.Net.Security.SslStream($client.GetStream(), $false)
    $ssl.AuthenticateAsServer($cert, $false, $false)  # cert validation failures on the client throw here
    $buf = New-Object byte[] 4096
    $null = $ssl.Read($buf, 0, $buf.Length)
    $resp = [System.Text.Encoding]::ASCII.GetBytes("HTTP/1.1 200 OK`r`nContent-Length: 0`r`nConnection: close`r`n`r`n")
    $ssl.Write($resp, 0, $resp.Length)
    $ssl.Flush()
    $ssl.Dispose()
} catch {
    # Aborted handshake (strict client refusing the cert) — expected in one test.
} finally {
    if ($client) { $client.Close() }
    $listener.Stop()
}
