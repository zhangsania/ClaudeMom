using System;
using System.Drawing;
using System.IO;
using System.Net;
using System.Net.Http;
using System.Threading;
using System.Threading.Tasks;
using System.Windows.Forms;

namespace YClaudeDownloads
{
    internal sealed class Window : Form
    {
        private readonly ComboBox choices = new ComboBox();
        private readonly ProgressBar progress = new ProgressBar();
        private readonly Label stage = new Label(), detail = new Label(), file = new Label();
        private readonly Button download = new Button(), cancel = new Button();
        private CancellationTokenSource active;
        private bool closeOnCancel;

        private T Place<T>(T item, int x, int y, int width, int height, string text) where T : Control
        {
            item.SetBounds(x, y, width, height);
            item.Text = text;
            Controls.Add(item);
            return item;
        }

        internal Window()
        {
            Text = "YClaude 下载工具 0.1.31";
            Icon = Icon.ExtractAssociatedIcon(Application.ExecutablePath);
            Font = new Font("Microsoft YaHei UI", 10F);
            AutoScaleDimensions = new SizeF(96, 96);
            AutoScaleMode = AutoScaleMode.Dpi;
            ClientSize = new Size(600, 364);
            FormBorderStyle = FormBorderStyle.FixedSingle;
            MaximizeBox = false;
            StartPosition = FormStartPosition.CenterScreen;
            BackColor = Color.FromArgb(250, 249, 246);
            ForeColor = Color.FromArgb(39, 38, 35);
            Place(new Label(), 24, 20, 550, 38, "YClaude  ·  下载中心").Font = new Font(Font.FontFamily, 17, FontStyle.Bold);
            Place(new Label(), 26, 63, 548, 26, "download.yueziyue.uk     /     仅保存原始文件，完成后校验 SHA-256").ForeColor = Color.DimGray;
            Place(choices, 26, 104, 548, 32, "");
            choices.DropDownStyle = ComboBoxStyle.DropDownList;
            choices.AccessibleName = "选择安装包";
            Place(file, 26, 143, 548, 26, "").ForeColor = Color.DimGray;
            Place(stage, 26, 181, 548, 28, "等待下载");
            Place(progress, 26, 212, 548, 12, "").AccessibleName = "下载进度";
            Place(detail, 26, 234, 548, 54, "选择文件和保存位置。").AutoEllipsis = true;
            Place(cancel, 324, 301, 110, 39, "取消").Enabled = false;
            Place(download, 446, 301, 128, 39, "下载文件");
            download.FlatStyle = FlatStyle.Flat;
            download.FlatAppearance.BorderSize = 0;
            download.BackColor = Color.FromArgb(163, 68, 43);
            download.ForeColor = Color.White;
            choices.SelectedIndexChanged += delegate {
                file.Text = ((Package)choices.SelectedItem).Name;
                progress.Value = 0;
                stage.Text = "等待下载";
                detail.Text = "选择文件和保存位置。";
                download.Text = "下载文件";
            };
            choices.Items.AddRange(Package.ReadAll());
            choices.SelectedIndex = 0;
            download.Click += OnDownload;
            cancel.Click += delegate { CancelTransfer(); };
            FormClosing += delegate(object sender, FormClosingEventArgs e) {
                if (active == null) return;
                closeOnCancel = true;
                e.Cancel = true;
                CancelTransfer();
            };
        }

        private void CancelTransfer()
        {
            cancel.Enabled = false;
            if (active != null) active.Cancel();
        }

        private void ShowUpdate(Package package, Update update)
        {
            int percent = update.Attempt == 0 ? 100 : (int)Math.Min(99, update.Bytes * 100 / package.Bytes);
            progress.Value = percent;
            stage.Text = update.Phase + (update.Attempt > 1 ? "  ·  第 " + update.Attempt + " 次尝试" : "") + "     " + percent + "%";
            detail.Text = string.Format("{0:F1} / {1:F1} MiB", update.Bytes / 1048576.0, package.Bytes / 1048576.0);
            if (update.Rate > 0) detail.Text += string.Format("     {0:F1} MiB/s", update.Rate / 1048576.0);
        }

        private async void OnDownload(object sender, EventArgs e)
        {
            if (active != null) return;
            Package package = (Package)choices.SelectedItem;
            string path;
            using (var picker = new SaveFileDialog { FileName = package.Name, Title = "保存到新文件", OverwritePrompt = false })
            {
                if (picker.ShowDialog(this) != DialogResult.OK) return;
                path = picker.FileName;
            }
            var cancellation = new CancellationTokenSource();
            active = cancellation;
            choices.Enabled = download.Enabled = false;
            cancel.Enabled = true;
            progress.Value = 0;
            var reporter = new Progress<Update>(u => {
                if (active == cancellation && !cancellation.IsCancellationRequested) ShowUpdate(package, u);
            });
            try
            {
                using (var client = new HttpClient(new HttpClientHandler {
                    ServerCertificateCustomValidationCallback = Package.VerifyMirror,
                    AllowAutoRedirect = false, UseCookies = false, UseDefaultCredentials = false,
                    AutomaticDecompression = DecompressionMethods.None
                }))
                {
                    await Task.Run(() => Transfer.Save(client, package, path, reporter, cancellation.Token));
                }
                ShowUpdate(package, new Update { Phase = "已保存，SHA-256 校验通过", Bytes = package.Bytes });
                detail.Text = path;
                download.Text = "再次下载";
            }
            catch (OperationCanceledException)
            {
                stage.Text = "下载已取消";
                detail.Text = "可以重新选择文件并下载。";
                progress.Value = 0;
            }
            catch (Exception error)
            {
                stage.Text = "下载未完成";
                detail.Text = error.Message;
                download.Text = "重新下载";
            }
            finally
            {
                active = null;
                cancellation.Dispose();
                choices.Enabled = download.Enabled = true;
                cancel.Enabled = false;
                if (closeOnCancel) Close();
            }
        }

        [STAThread]
        private static void Main()
        {
            ServicePointManager.SecurityProtocol = SecurityProtocolType.Tls12;
            Application.EnableVisualStyles();
            Application.SetCompatibleTextRenderingDefault(false);
            Application.Run(new Window());
        }
    }
}
