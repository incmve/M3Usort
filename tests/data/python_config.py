# Configuration variables
url = "enc:gAAAAABrD-vlvG0eYNt0ATP9K26NRFJdGvF0GxHasi6iS8oILf9iJZb9oYGWHvmgQwKijp4kGmSk3W-GuPw0fMKO6OXyR1T-Q2Z3VfwUxzbFtzMPg5ZQyMan3_ROfMLwd1xgPJoDXfIo6awVZpWUXZerC7D7XK0q3K2HJQsuldGt4E-bLl1ghL3t__9-vauSyZLPv3fDvj7g"
output = "sorted.m3u"
base_dir = "/data/M3Usort"
maxage_before_download = "4"
movies_dir = "/data/media/movies"
series_dir = "/data/media/tv"
admin_password = "scrypt:32768:8:1$viV2DrI1N48T1nmT$49f66a572a52961785369d13330d28e9e76507de3716a273644339c547aa3013ee2f624bbdcc2c03b1120bd3dd314a53e2f8362b62c3f0a102f4973798297be9"
playlist_password = "scrypt:32768:8:1$ArNdbXBpw1kPiz2x$a768d53336c68eca94d0115bb81597a235f769831b5ae7ed55720e8ee1bb0844c49fffd1eb229ef713878e63f235160d2172280a19a3ee7c9e1186c565b27502"
port_number = "5050"
enable_scheduler = "1"
overwrite_series = "0"
overwrite_movies = "0"
scan_interval = "2"
hide_webserver_logs = "1"

# List of channel groups to whitelist
desired_group_titles = [
    "F1 TV Pro Streams",
    "NL Viaplay",
]

# List of specific target channel names, in the desired order
new_group_title = "NL Custom"
target_channel_names = [
    "F1TV: Race Channel ¹⁰⁸⁰ᵖ  (ENG Commentaar)",
    "NL: Viaplay TV  ¹⁰⁸⁰ᵖ",
]
wanted_series = [
    "Power moves",
    "american chopper",
]
wanted_movies = [
    "Big game",
    "The Adventures of Cliff Booth",
]
match_type = "2"
jellyfin_enabled = "1"
jellyfin_url = "http://127.0.0.1:5098"
jellyfin_api_key = "enc:gAAAAABrD-vlq_cptnDXv0teDo684n8VOm15hpytF5FMNoLk31ExmE40NNXRUF5xp_eBPZ0cSk6h_MGCPoVuAlqd_cO1JJH-WYXJQJHkWiRPjmtuA9Xk_wHIXra2snkmJKoXq1Db6giV"
debug = "no"
tmdb_api_key = "enc:gAAAAABrD-vlbexHU4pqjCSQSHg7G_L8_FEMsfNhmEn6KPQ6A8OhwTpX_Md6fPqfJjRqgc1jEmyDLHHcXbw1BUi67x152RxN7A=="
smb_enabled = "1"
smb_host = "127.0.0.1:4446"
smb_share = "BACKUPS"
smb_path = ""
smb_username = "nasuser"
smb_password = "enc:gAAAAABrD-vly0TiAAbnU3SkMbmhCj9uMMlotx1aU6VZ6ZnFX1V5iSXT62PgfCzRh0Ghc13b4HYeZn528hyj8nunRBWx_2JWwA=="
backup_scheduled = "1"
backup_time = "02:00"
backup_keep = "2"
cast_enrich_enabled = "1"
cast_enrich_time = "03:00"
tmdb_enrich_enabled = "1"
tmdb_enrich_time = "02:00"
