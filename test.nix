# VM test of the module in both modes: nix-build test.nix
{ pkgs ? import <nixpkgs> { } }:

let
  # Search server and CDN in one (without range requests, hence faststart)
  site = pkgs.runCommand "site" { nativeBuildInputs = [ pkgs.ffmpeg ]; } ''
    mkdir $out
    ffmpeg -f lavfi -i testsrc2=s=320x180:d=5 -f lavfi -i sine=d=5 -c:v libx264 -c:a aac -movflags +faststart $out/v.mp4
  '';
  server = pkgs.writeText "server.py" ''
    import http.server, json

    class Handler(http.server.SimpleHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers["Content-Length"]))
            video = {"id": "1", "channel": "ARD", "topic": "Test", "title": "Eins (S01/E02)", "duration": 5,
                     "timestamp": 1700000000, "url_video": "http://127.0.0.1:8000/v.mp4"}
            data = json.dumps({"result": {"results": [video], "queryInfo": {"totalResults": 1}}, "err": None}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    http.server.ThreadingHTTPServer(("127.0.0.1", 8000), Handler).serve_forever()
  '';
  api = "http://127.0.0.1:8000/api";
  common = {
    imports = [ ./module.nix ];
    users.users.alice = {
      isNormalUser = true;
      uid = 1000;
      linger = true;
    };
    users.users.bob.isNormalUser = true;
    environment.systemPackages = [
      pkgs.sqlite
      pkgs.tmux
    ];
    environment.sessionVariables.MEDIATHEK_API_URL = api;
    systemd.services.site = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        WorkingDirectory = site;
        ExecStart = "${pkgs.python3}/bin/python3 ${server}";
      };
    };
  };
in
pkgs.testers.runNixOSTest {
  name = "mediathek";

  nodes.system = {
    imports = [ common ];
    services.mediathek = {
      enable = true;
      users = [ "alice" ];
      downloadDirs = [ "/srv/videos" ];
    };
    systemd.tmpfiles.rules = [ "d /srv/videos 2775 root mediathek -" ];
    systemd.services.mediathek-search.environment.MEDIATHEK_API_URL = api;
  };

  nodes.user = {
    imports = [ common ];
    services.mediathek = {
      enable = true;
      mode = "user";
      users = [ "alice" ];
    };
    systemd.user.services.mediathek-search.environment.MEDIATHEK_API_URL = api;
  };

  testScript = ''
    def subscribe(m, directory):
        """Creates an automatic subscription in the TUI."""
        m.succeed("su - alice -c 'tmux new-session -d -s m -x 150 -y 40 mediathek'")
        keys = lambda k: m.succeed(f"su - alice -c \"tmux send-keys -t m {k}\"")
        screen = lambda text: m.wait_until_succeeds(f"su - alice -c 'tmux capture-pane -p -t m' | grep -F '{text}'", 60)
        screen("Search")
        keys("F2 n")
        screen("New subscription")
        keys("Test Down '#Test' Down C-u " + directory + " Down Down Space F10")
        screen("match")
        # only future videos, then forget the known one
        keys("n")
        screen("0 new hit")
        assert "not running" not in m.succeed("su - alice -c 'tmux capture-pane -p -t m'")


    start_all()

    with subtest("system service"):
        system.wait_for_unit("mediathek-download.service")
        system.wait_for_open_port(8000)
        system.wait_for_file("/var/lib/mediathek/mediathek.db")
        subscribe(system, "/srv/videos")
        system.succeed("su - alice -c 'sqlite3 /var/lib/mediathek/mediathek.db \"DELETE FROM hits\"'")
        system.succeed("systemctl start mediathek-search.service")
        system.wait_until_succeeds("test -s '/srv/videos/Test/Season 01/Test - S01E02.mkv'", 60)
        system.succeed("su - alice -c 'rm \"/srv/videos/Test/Season 01/Test - S01E02.mkv\"'")
        system.fail("su - bob -c 'ls /var/lib/mediathek'")
        system.succeed("systemctl stop mediathek-download.service")
        system.succeed("systemctl is-active mediathek-search.timer")

    with subtest("user service"):
        user.wait_for_unit("mediathek-download.service", "alice")
        user.wait_for_open_port(8000)
        db = "/home/alice/.local/state/mediathek/mediathek.db"
        user.wait_for_file(db)
        subscribe(user, "/home/alice/Videos")
        user.succeed(f"su - alice -c 'sqlite3 {db} \"DELETE FROM hits\"'")
        user.systemctl("start mediathek-search.service", "alice")
        user.wait_until_succeeds("test -s '/home/alice/Videos/Test/Season 01/Test - S01E02.mkv'", 60)
        user.fail("pgrep -u bob mediathek")
  '';
}
