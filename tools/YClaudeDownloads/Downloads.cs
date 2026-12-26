using System;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Net.Security;
using System.Reflection;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Threading;
using System.Threading.Tasks;

[assembly: AssemblyTitle("YClaude Downloads")]
[assembly: AssemblyProduct("YClaude Downloads")]
[assembly: AssemblyVersion("0.1.31.0")]

namespace YClaudeDownloads
{
    internal sealed class Package
    {
        // Dedicated mirror leaf, SHA-256 over DER. Rotate with the mirror certificate.
        private const string LeafSha256 = "FAE63B2674F15D1780D326628DD0873F5CA47D95D8DD83E812A2F979A41923FC";

        internal static bool IsMirror(Uri uri)
        {
            return uri != null && uri.IsAbsoluteUri && uri.Scheme == "https" &&
                uri.Host == "download.yueziyue.uk" && uri.Port == 8443 &&
                uri.UserInfo == "" && uri.Query == "" && uri.Fragment == "" &&
                uri.AbsolutePath.StartsWith("/yclaude/", StringComparison.Ordinal);
        }

        internal static bool VerifyMirror(HttpRequestMessage request, X509Certificate2 certificate,
            X509Chain chain, SslPolicyErrors errors)
        {
            if (request == null || !IsMirror(request.RequestUri) || certificate == null ||
                (errors & ~SslPolicyErrors.RemoteCertificateChainErrors) != SslPolicyErrors.None)
                return false;
            var now = DateTime.UtcNow;
            if (now < certificate.NotBefore.ToUniversalTime() || now > certificate.NotAfter.ToUniversalTime())
                return false;
            using (var sha = SHA256.Create())
                return BitConverter.ToString(sha.ComputeHash(certificate.RawData)).Replace("-", "") == LeafSha256;
        }

        internal readonly string Title, Name, Digest;
        internal readonly Uri Address;
        internal readonly long Bytes;

        internal Package(string line)
        {
            string[] fields = line.Split('|');
            Title = fields[0];
            Name = fields[1];
            Address = new Uri(fields[2], UriKind.Absolute);
            Bytes = long.Parse(fields[3], System.Globalization.CultureInfo.InvariantCulture);
            Digest = fields[4];
            if (!IsMirror(Address) ||
                Digest.Length != 64 || Bytes <= 0 || Name != Path.GetFileName(Name))
                throw new InvalidDataException("Invalid embedded package.");
        }

        internal static Package[] ReadAll()
        {
            var list = new System.Collections.Generic.List<Package>();
            using (var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream("packages"))
            using (var reader = new StreamReader(stream))
            {
                string line;
                while ((line = reader.ReadLine()) != null)
                    if (line.Length > 0) list.Add(new Package(line));
            }
            return list.ToArray();
        }

        public override string ToString()
        {
            return Title + "     " + (Bytes / 1048576.0).ToString("F1") + " MiB";
        }
    }

    internal sealed class Update
    {
        internal int Attempt;
        internal long Bytes;
        internal double Rate;
        internal string Phase;
    }

    internal static class Transfer
    {
        private static async Task Fetch(HttpClient client, Package package, FileStream output,
            int attempt, IProgress<Update> progress, CancellationToken stop)
        {
            progress.Report(new Update { Attempt = attempt, Phase = "正在连接" });
            using (var timeout = CancellationTokenSource.CreateLinkedTokenSource(stop))
            {
                timeout.CancelAfter(30000);
                using (var response = await client.GetAsync(package.Address, HttpCompletionOption.ResponseHeadersRead, timeout.Token))
                using (timeout.Token.Register(response.Dispose))
                {
                    int code = (int)response.StatusCode;
                    if (code == 408 || code >= 500) throw new HttpRequestException("HTTP " + code);
                    if (response.StatusCode != HttpStatusCode.OK)
                        throw new InvalidDataException("下载站返回 HTTP " + code + "，已停止下载。");
                    var headers = response.Content.Headers;
                    if (headers.ContentEncoding.Count != 0 ||
                        (headers.ContentLength.HasValue && headers.ContentLength.Value != package.Bytes))
                        throw new InvalidDataException("文件大小或编码与版本清单不符。");
                    using (var input = await response.Content.ReadAsStreamAsync())
                    using (var sha = SHA256.Create())
                    {
                        byte[] buffer = new byte[131072];
                        var timer = Stopwatch.StartNew();
                        long count = 0, previous = -150;
                        while (true)
                        {
                            timeout.CancelAfter(30000);
                            int length;
                            try { length = await input.ReadAsync(buffer, 0, buffer.Length, timeout.Token); }
                            catch (IOException e) { throw new HttpRequestException("网络连接中断。", e); }
                            if (length == 0) break;
                            count += length;
                            if (count > package.Bytes) throw new InvalidDataException("文件超过预期大小。");
                            sha.TransformBlock(buffer, 0, length, buffer, 0);
                            await output.WriteAsync(buffer, 0, length, stop);
                            long elapsed = timer.ElapsedMilliseconds;
                            if (elapsed - previous >= 150)
                            {
                                previous = elapsed;
                                progress.Report(new Update { Attempt = attempt, Phase = "正在下载", Bytes = count,
                                    Rate = 1000.0 * count / Math.Max(1, elapsed) });
                            }
                        }
                        timeout.Token.ThrowIfCancellationRequested();
                        if (count != package.Bytes) throw new HttpRequestException("下载中断，文件长度不足。");
                        sha.TransformFinalBlock(buffer, 0, 0);
                        progress.Report(new Update { Attempt = attempt, Phase = "正在校验 SHA-256", Bytes = count });
                        string digest = BitConverter.ToString(sha.Hash).Replace("-", "");
                        if (!digest.Equals(package.Digest, StringComparison.OrdinalIgnoreCase))
                            throw new InvalidDataException("SHA-256 校验失败，未保存文件。");
                    }
                }
            }
        }

        internal static async Task Save(HttpClient client, Package package, string destination,
            IProgress<Update> progress, CancellationToken stop)
        {
            if (File.Exists(destination)) throw new IOException("目标已存在，请选择新的文件名。");
            string partial = Path.Combine(Path.GetDirectoryName(destination), Guid.NewGuid().ToString("N") + ".part");
            bool owned = false;
            try
            {
                using (var output = new FileStream(partial, FileMode.CreateNew, FileAccess.Write, FileShare.None, 131072, true))
                {
                    owned = true;
                    for (int attempt = 1; ; attempt++)
                    {
                        stop.ThrowIfCancellationRequested();
                        output.SetLength(0);
                        output.Position = 0;
                        try
                        {
                            await Fetch(client, package, output, attempt, progress, stop);
                            await output.FlushAsync(stop);
                            break;
                        }
                        catch (Exception error)
                        {
                            stop.ThrowIfCancellationRequested();
                            if (!(error is HttpRequestException || error is OperationCanceledException ||
                                  error is ObjectDisposedException)) throw;
                            if (attempt == 3) throw new IOException("下载失败，请稍后重试。", error);
                        }
                        progress.Report(new Update { Attempt = attempt + 1, Phase = "连接中断，准备重试" });
                        await Task.Delay(600 * attempt, stop);
                    }
                }
                stop.ThrowIfCancellationRequested();
                File.Move(partial, destination);
                owned = false;
                progress.Report(new Update { Phase = "已保存，SHA-256 校验通过", Bytes = package.Bytes });
            }
            finally
            {
                if (owned) File.Delete(partial);
            }
        }
    }
}
