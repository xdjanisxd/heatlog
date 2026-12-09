# Doğrulama

9 Aralık 2026 tarihli Linux masaüstü denemesinde, kontrollü bir Python sürecinin CPU kullanımı süreç kapatıldıktan ve toplayıcı yeniden başlatıldıktan sonra geçmişten okunabildi.

| Ölçüm | Kaydedilen değer |
| --- | --- |
| Yerel aralık bitişi | 2026-12-09 10:36:00.775186 |
| Toplam CPU | %8,45 |
| Yük sürecinin katkısı | 6,27 yüzde puanı |
| Süreç | PID 440066, `hl-440066`, `/usr/bin/python3.13` |
| Süreç RSS | 9,26 MiB |
| Kapsam | Kısmi |
| Yeniden başlatma boşluğu | 10:36:00.775186 – 10:36:05.988397 |

`peaks` aynı aralığı yeniden başlatmadan sonra listeledi. `at` uygulamayı, `at --by process` ise PID'yi ve katkısını gösterdi. Bu deneme masaüstü kullanıcısıyla, geçici bir geçmiş dizininde yapıldı.

Rust testleri CPU ve ağ sayaçlarını, RAM birimlerini, PID yeniden kullanımını, çalıştırılabilir dosya kimliğini, kayıp aralıkları, günlük depolamayı ve UTC saklama sınırlarını kapsar. SQLite kapasite sınırıyla başarısız işlem ve ardından başarılı yazma sınandı. Son sürümde, açık kalan bir salt okunur WAL işlemi eski görünümü korurken toplayıcının yeni aralığı yazabildiği doğrulandı. TUI, 80×24 terminalde geçmiş SQLite kayıtlarıyla denendi.

Systemd birimi `systemd-analyze verify` ile kontrol edildi. Hedef makinede sistem kurulumu, okuyucu grubunun erişimi ve ilk oturumdan önce oluşan kayıtlar kullanıcı denemesine bırakıldı.

## Kaynak ölçümü

`scripts/measure.py` gerçek masaüstünde 30 dakika boyunca tek toplayıcı çalıştırır. CPU değeri sürecin kullanıcı ve çekirdek CPU sürelerinin toplamının geçen süreye oranıdır. RSS, Linux'un bildirdiği tepe değerdir. Disk tahmini, boş başlayan dizindeki SQLite dosyalarının ve yan dosyaların büyüklüğünden hesaplanır. Süreç ve iş yükü değiştikçe bu tahmin de değişir. Değerlendirme hedefleri 500'e kadar süreçte tek çekirdeğin %1'inden az CPU ve 25 MiB altında tepe RSS'dir.

Başlatılan masaüstü ölçümünün çıktısı tamamlandığında `docs/desktop-measurement.json` dosyasına kaydedilir.
