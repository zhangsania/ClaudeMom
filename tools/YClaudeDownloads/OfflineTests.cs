using System;
using System.Collections.Generic;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Threading;
using System.Threading.Tasks;

namespace YClaudeDownloads
{
    internal sealed class Check : HttpMessageHandler, IProgress<Update>
    {
        private readonly List<Update> events = new List<Update>();
        private Func<HttpResponseMessage> respond;
        private int calls;
        private CancellationTokenSource cancel;

        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request, CancellationToken token)
        {
            calls++;
            return Task.FromResult(respond());
        }

        public void Report(Update update)
        {
            events.Add(update);
            if (cancel != null && update.Bytes > 0) cancel.Cancel();
        }

        private static void Require(bool condition)
        {
            if (!condition) throw new InvalidDataException("Offline test failed.");
        }

        private async Task Run(string site, string temp)
        {
            using (var client = new HttpClient(this, false))
            {
                var files = Package.ReadAll();
                Require(files.Length == 3);
                Require(!Package.IsMirror(new Uri("https://download.yueziyue.uk/yclaude/test")));
                Require(!Package.IsMirror(new Uri("https://fixture.invalid:8443/yclaude/test")));
                Require(!Package.IsMirror(new Uri("https://download.yueziyue.uk:8443/yclaude/test?key=fixture")));
                Require(!Package.IsMirror(new Uri("https://download.yueziyue.uk:8443/yclaude/../test")));
                Require(!Package.VerifyMirror(null, null, null, System.Net.Security.SslPolicyErrors.None));
                foreach (var package in files)
                {
                    string source = Path.Combine(site, package.Address.AbsolutePath.TrimStart('/'));
                    string target = Path.Combine(temp, package.Name);
                    calls = 0;
                    events.Clear();
                    respond = () => calls == 1 ? new HttpResponseMessage(HttpStatusCode.ServiceUnavailable) :
                        new HttpResponseMessage(HttpStatusCode.OK) { Content = new StreamContent(File.OpenRead(source)) };
                    await Transfer.Save(client, package, target, this, CancellationToken.None);
                    Require(calls == 2 && new FileInfo(target).Length == package.Bytes);
                    Require(events.Exists(u => u.Attempt == 2 && u.Bytes > 0 && u.Bytes < package.Bytes));
                    Require(events[events.Count-1].Attempt == 0 && events[events.Count-1].Bytes == package.Bytes);
                    try { await Transfer.Save(client, package, target, this, CancellationToken.None); throw new Exception("replaced file"); }
                    catch (IOException) { Require(calls == 2); }
                    Console.WriteLine("PASS progress, retry, SHA-256, existing file: " + package.Name);
                    File.Delete(target);
                }
                var bad = new Package("test|sample.zip|https://download.yueziyue.uk:8443/yclaude/test.zip|3|" + new string('0',64));
                var path = Path.Combine(temp, bad.Name);
                foreach (var code in new[] {HttpStatusCode.OK, HttpStatusCode.Redirect, HttpStatusCode.NotFound})
                {
                    calls = 0;
                    respond = () => new HttpResponseMessage(code) { Content = new ByteArrayContent(new byte[3]) };
                    try { await Transfer.Save(client, bad, path, this, CancellationToken.None); throw new Exception("unexpected success"); }
                    catch (InvalidDataException) { Require(calls == 1 && !File.Exists(path)); }
                }
                respond = () => new HttpResponseMessage(HttpStatusCode.OK) { Content = new ByteArrayContent(new byte[3]) };
                using (cancel = new CancellationTokenSource())
                {
                    try { await Transfer.Save(client, bad, path, this, cancel.Token); throw new Exception("not cancelled"); }
                    catch (OperationCanceledException) { Require(cancel.IsCancellationRequested); }
                }
                Require(Directory.GetFileSystemEntries(temp).Length == 0);
                Console.WriteLine("PASS wrong checksum, redirect, HTTP 404, cancellation, partial cleanup");
            }
        }

        [STAThread]
        private static void Main(string[] args)
        {
            var temp = Directory.CreateDirectory(Path.Combine(args[1], "fixture-" + Guid.NewGuid().ToString("N")));
            using (var check = new Check()) check.Run(args[0], temp.FullName).GetAwaiter().GetResult();
            temp.Delete();
        }
    }
}
