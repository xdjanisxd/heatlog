# Heatlog

Heatlog, Linux'ta geçmişteki bir CPU tepesine hangi uygulamaların katkıda bulunduğunu gösterir. Sistem, süreç ve ağ sayaçlarını tek bir toplayıcı beş saniyede bir okur. Sorgular ve terminal arayüzü kaydedilmiş geçmişi kullanır.

## Kurulum

Rust/Cargo, bir C bağlayıcısı, `pkg-config` ve SQLite geliştirme dosyaları gerekir. SQLite 3.35 ve üzeri desteklenir. Debian'da geliştirme paketi `libsqlite3-dev` adını taşır.

```sh
cargo build --release --locked
sudo scripts/install.sh
sudo usermod -aG heatlog-readers "$USER"
```

Grup üyeliği bir sonraki oturumda etkinleşir. Kurulum, sistem açılışında başlayan `heatlog.service` birimini ve `/var/lib/heatlog` veri dizinini oluşturur. Servis durumu için `systemctl status heatlog`, günlükler için `journalctl -u heatlog` kullanılabilir. [Servis hesabı ve erişim izinleri](packaging/README.md)

## Geçmişte bir CPU tepesini inceleme

```sh
heatlog peaks --since yesterday --limit 10
heatlog at "2026-12-09 14:32:10"
heatlog at "2026-12-09 14:32:10" --by process
heatlog tui
```

`peaks` en yüksek ortalama CPU kullanımına sahip aralıkları sıralar. Çıktıdaki bitiş zamanını kesirli saniyelerle birlikte `at` komutuna verebilirsiniz. Aralık başlangıcı hariç, bitişi dahildir. Komutlar yerel saati kullanır. Saatin geri alındığı günlerde aynı yerel saat iki kez geçebilir. Böyle bir anı belirtmek için `2026-10-25T02:30:00+02:00` gibi UTC ofsetli bir zaman girin.

| Ölçüm | Yorum |
| --- | --- |
| CPU | Tüm çekirdeklerin kapasitesi %100'dür. Toplam CPU %70, uygulama katkısı 42 pp ise makinenin 42 yüzde puanını o uygulama kullanmıştır. |
| Unattributed CPU | Sistem ve ölçülebilen süreçlerin CPU sayaçları arasındaki farktır. Kesme süreleri ve kapanan süreçler bu farka dahildir. Süreç taraması ile sistem sayacının okunduğu anlar farklı olduğundan küçük negatif farklar oluşabilir. |
| RAM | Sistem kullanımı `MemTotal − MemAvailable` değeridir. Süreçler için aralık sonundaki RSS gösterilir. Paylaşılan sayfalar toplam RSS'ye birden fazla kez girebilir. |
| Ağ | Her arayüzün RX/TX bayt farkı gerçek ölçüm süresine bölünür. Fiziksel arayüz, VPN ve loopback ayrı satırlarda gösterilir. |
| Disk | Donanıma bağlı bütün disklerin okuma ve yazma hızları B/s olarak gösterilir. Bölümler ve sanal katmanlar toplamın dışında tutulur. [Linux disk sayaçları](https://docs.kernel.org/admin-guide/iostats.html) |
| Bellek baskısı | `Some` ölçüm aralığında en az bir görevin, `Full` tüm boşta olmayan görevlerin aynı anda bellek yüzünden beklediği sürenin yüzdesidir. [Linux PSI](https://docs.kernel.org/accounting/psi.html) |

Uygulamalar çalıştırılabilir dosyanın aygıt ve inode numarasına göre gruplanır. Bu kimliğe erişilemeyen süreçler adlarıyla gruplanır ve `[name only]` etiketi alır. `--by process` aynı ölçümü PID düzeyinde açar. Komut satırı argümanları kaydedilmez.

Toplayıcı ilk okumada sayaç tabanını kurar. Yeniden başlatma, askı, atlanan ölçüm ve sayaç sıfırlanması kayıt boşluğu oluşturabilir. Eksik bir süreç veya arayüz ölçümü kısmi kapsama olarak gösterilir. İki tarama arasında başlayıp biten bir sürecin adı belirlenemez.

## Terminal arayüzü

İlk ekranda CPU/RAM geçmişi, seçili aralığın uygulamaları ve arayüz hızları görünür. Sol/sağ oklarla aralık, Page Up/Page Down ile sayfa değiştirin. Yukarı/aşağı oklar ayrıntıları kaydırır. `p` uygulama ve süreç görünümleri arasında geçiş yapar, End son kayıtları yükler, `q` çıkar.

CPU ve RAM grafikleri, görünen aralığa göre ayrı ayrı ölçeklenir. Başlık seçili kaydın yüzdesini ve eksen sınırlarını gösterir. `a` ile otomatik ölçek ve sabit %0–100 ekseni arasında geçiş yapabilirsiniz. Kısa terminallerde grafikler tek satıra sığar.

Uygulama ve süreç listeleri başlangıçta CPU kullanımına göre azalan sıradadır. `s` CPU, RAM ve ad arasında geçiş yapar. CPU ve RAM için ilk yön çoktan aza, ad için A'dan Z'ye doğrudur. `r` yönü tersine çevirir. Başlıktaki `Sort` alanı seçili ölçütü ve yönü gösterir.

- `g` ile bir saate gidin. `14:30` seçili kaydın yerel gününü kullanır. Başka bir gün için `2026-12-09 14:30`, açık bir saat dilimi için RFC 3339 biçimi kullanılabilir. Girilen saati kapsayan aralık yoksa en yakın kayıt açılır.
- `/` ile seçili aralıkta uygulama adı arayın. Boş bir arama tüm uygulamaları listeler. `Enter` ile sonuçları açın, yukarı/aşağı oklarla seçin ve `Enter` ile sabitleyin. Sabitlenen uygulamanın CPU ve RAM geçmişi zaman çizelgesinde görünür. Grafiğin altında seçili kaydın değeri ve grafiğin ölçeği yer alır. `u` sabitlemeyi kaldırır.
- `-` ile örnek görünümünden 10 dakika, 1 saat ve 24 saatlik görünümlere geçin. `+` ile yakınlaşın. Geniş görünümlerde her sütun zaman dilimindeki en yüksek ölçümleri gösterir. Sol/sağ okla bir sütuna geçtiğinizde ayrıntıda o sütunun en yüksek CPU kaydı seçilir.

## Saklama ve doğrulama

Her aralık bitiş zamanının UTC gününe ait SQLite dosyasına tek işlemde yazılır. Toplayıcı açılışta ve gün değişiminde bugün ile önceki altı UTC gününü korur. Her günün verisi kendi başına okunabilir. Süreç kimlikleri ve değişmeyen ölçümler tekrar kullanılır. Dolu disk nedeniyle tamamlanamayan işlem geri alınır ve toplayıcı sonraki aralıkta yazmayı yeniden dener.

Ayrı bir dizinde denemek için toplayıcıya ve sorgu komutlarına aynı `HEATLOG_DATA_DIR` değerini verin. Dizin başına tek toplayıcı çalışabilir.

```sh
cargo test --locked
HEATLOG_BIN=target/release/heatlog python3 tests/acceptance.py
python3 scripts/measure.py target/release/heatlog
```

Son komut geçici bir dizinde 30 dakikalık ölçüm yapar. Tek çekirdeğe göre CPU maliyetini, tepe RSS'yi, süreç sayısını, tarama süresini, kaçırılan aralıkları ve yedi günlük disk tahminini bildirir. [Doğrulama ve ölçüm sonuçları](docs/validation.md)
