package main

import (
	"bytes"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"os"
	"regexp"
	"sync"
	"time"
)

type instance struct {
	name     string
	url      *url.URL
	proxy    *httputil.ReverseProxy
	requests sync.WaitGroup
	streams  sync.WaitGroup
}

type service struct {
	kind, port, path string
	writes           sync.RWMutex
	mu               sync.Mutex
	live             *instance
}

func (s *service) target(name string) *instance {
	u := &url.URL{Scheme: "http", Host: name + s.port}
	return &instance{name: name, url: u, proxy: httputil.NewSingleHostReverseProxy(u)}
}

func open(kind, port string) *service {
	path := "/state/" + kind + "/active"
	name, err := os.ReadFile(path)
	if err != nil {
		log.Fatal(err)
	}
	if len(name) == 0 {
		name, err = os.ReadFile("/state/" + kind + "/bootstrap")
		if err != nil {
			log.Fatal(err)
		}
	}
	s := &service{kind: kind, port: port, path: path}
	s.live = s.target(string(name))
	return s
}

func (s *service) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	if s.kind != "edge" && r.Method != "GET" && r.Method != "HEAD" {
		s.writes.RLock()
		defer s.writes.RUnlock()
	}
	s.mu.Lock()
	target := s.live
	target.requests.Add(1)
	s.mu.Unlock()
	defer target.requests.Done()
	target.proxy.ServeHTTP(w, r)
}

type streamWriter struct{ http.ResponseWriter }

func (w streamWriter) Write(b []byte) (int, error) {
	rc := http.NewResponseController(w.ResponseWriter)
	rc.SetWriteDeadline(time.Now().Add(10 * time.Second))
	n, err := w.ResponseWriter.Write(b)
	if err == nil {
		err = rc.Flush()
	}
	rc.SetWriteDeadline(time.Time{})
	return n, err
}

func (s *service) events(w http.ResponseWriter, r *http.Request) {
	var previous *instance
	defer func() {
		if previous != nil {
			previous.streams.Done()
		}
	}()
	for {
		s.mu.Lock()
		target := s.live
		if target == previous {
			s.mu.Unlock()
			return
		}
		target.streams.Add(1)
		s.mu.Unlock()
		req, _ := http.NewRequestWithContext(r.Context(), "GET", target.url.String()+"/api/events", nil)
		req.Header = r.Header.Clone()
		req.Header.Del("X-Map-Resume")
		req.Header.Set("Accept-Encoding", "identity")
		if previous != nil {
			req.Header.Set("X-Map-Resume", "1")
		}
		response, err := http.DefaultTransport.RoundTrip(req)
		if err != nil || response.StatusCode != 200 {
			target.streams.Done()
			if err == nil {
				response.Body.Close()
			}
			if previous == nil {
				http.Error(w, "stream unavailable", 502)
			}
			return
		}
		if previous == nil {
			for key, values := range response.Header {
				w.Header()[key] = values
			}
			w.Header().Set("X-Content-Type-Options", "nosniff")
			w.Header().Set("X-Frame-Options", "DENY")
			w.Header().Set("Referrer-Policy", "strict-origin-when-cross-origin")
			w.WriteHeader(200)
		} else {
			previous.streams.Done()
		}
		previous = target
		_, err = io.Copy(streamWriter{w}, response.Body)
		response.Body.Close()
		if err != nil || r.Context().Err() != nil {
			return
		}
	}
}

var busy = errors.New("writer busy")

func (s *service) command(target *instance, action string, body []byte) ([]byte, error) {
	path := "/state/" + s.kind + "/" + target.name + ".sock"
	conn, err := net.DialTimeout("unix", path, 3*time.Second)
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	conn.SetDeadline(time.Now().Add(45 * time.Second))
	if _, err = fmt.Fprintln(conn, action); err != nil {
		return nil, err
	}
	if _, err = conn.Write(body); err != nil {
		return nil, err
	}
	if err = conn.(*net.UnixConn).CloseWrite(); err != nil {
		return nil, err
	}
	data, err := io.ReadAll(conn)
	if err != nil {
		return nil, err
	}
	if string(data) == "busy\n" {
		return nil, busy
	}
	payload, ok := bytes.CutPrefix(data, []byte("ok\n"))
	if !ok {
		return nil, fmt.Errorf("%s refused %s", target.name, action)
	}
	return payload, nil
}

func (s *service) record(name string) error {
	if err := os.WriteFile(s.path+".new", []byte(name), 0644); err != nil {
		return err
	}
	return os.Rename(s.path+".new", s.path)
}

func (s *service) transfer(old, next *instance) error {
	deadline := time.Now().Add(time.Minute)
	for {
		s.writes.Lock()
		data, err := s.command(old, "freeze", nil)
		if err == busy {
			s.writes.Unlock()
			if time.Now().After(deadline) {
				return err
			}
			time.Sleep(40 * time.Millisecond)
			continue
		}
		if err == nil {
			_, err = s.command(next, "load", data)
		}
		if err == nil {
			err = s.record(next.name)
		}
		if err != nil {
			if _, resumeErr := s.command(old, "start", nil); resumeErr != nil {
				log.Print(resumeErr)
			}
			s.writes.Unlock()
		}
		return err
	}
}

func (s *service) swap(name string) error {
	old := s.live
	if old.name == name {
		return nil
	}
	next := s.target(name)
	if s.kind != "edge" {
		if _, err := s.command(next, "ping", nil); err != nil {
			return err
		}
		if err := s.transfer(old, next); err != nil {
			return err
		}
	} else if err := s.record(name); err != nil {
		return err
	}
	s.mu.Lock()
	s.live = next
	s.mu.Unlock()
	if s.kind == "server" {
		if _, err := s.command(old, "drain", nil); err != nil {
			log.Print(err)
		} else {
			old.streams.Wait()
		}
	}
	if s.kind != "edge" {
		_, err := s.command(next, "start", nil)
		s.writes.Unlock()
		if err != nil {
			return err
		}
	}
	old.requests.Wait()
	log.Printf("%s: %s -> %s", s.kind, old.name, name)
	return nil
}

func listen(port string, handler http.Handler) {
	server := http.Server{Addr: port, Handler: handler, ReadHeaderTimeout: 10 * time.Second}
	log.Fatal(server.ListenAndServe())
}

func main() {
	edge, server, ingest := open("edge", ":80"), open("server", ":3000"), open("ingest", ":3010")
	go listen(":8080", http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Map-Router", "live")
		if r.URL.Path == "/api/events" && r.Method == "GET" {
			server.events(w, r)
			return
		}
		edge.ServeHTTP(w, r)
	}))
	go listen(":3000", server)
	go listen(":3010", ingest)
	services := map[string]*service{"edge": edge, "server": server, "ingest": ingest}
	path := "/state/admin.sock"
	os.Remove(path)
	socket, err := net.Listen("unix", path)
	if err != nil {
		log.Fatal(err)
	}
	var changes sync.Mutex
	valid := regexp.MustCompile("^[a-z0-9-]+$")
	log.Fatal(http.Serve(socket, http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		changes.Lock()
		defer changes.Unlock()
		s, name := services[r.URL.Query().Get("service")], r.URL.Query().Get("name")
		if s == nil || !valid.MatchString(name) || r.Method != "POST" {
			http.Error(w, "invalid request", 400)
			return
		}
		if err := s.swap(name); err != nil {
			http.Error(w, err.Error(), 503)
			return
		}
		fmt.Fprintln(w, name)
	})))
}
