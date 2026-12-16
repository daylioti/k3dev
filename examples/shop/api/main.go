// The demo shop's backend: `api` serves the product listing, `api worker`
// keeps stock levels in Redis up to date.
//
// GET /api/products ranks the whole catalogue and renders the top of it as
// JSON. With CACHE=on the rendered answer is kept in Redis for a minute and
// served from there. Every request also counts a page view in Redis.
package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"io"
	"log"
	"math"
	"net"
	"net/http"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"
)

type Product struct {
	ID       int      `json:"id"`
	Name     string   `json:"name"`
	Category string   `json:"category"`
	Price    float64  `json:"price"`
	Rating   float64  `json:"rating"`
	Sold     int      `json:"sold"`
	Tags     []string `json:"tags"`
	Score    float64  `json:"score"`
}

const catalogueSize = 2500

// The catalogue as it would come out of a database export: JSON text.
var catalogue = func() []byte {
	kinds := []string{"mug", "lamp", "chair", "desk", "shelf", "rug", "clock", "vase"}
	ps := make([]Product, catalogueSize)
	for i := range ps {
		k := kinds[i%len(kinds)]
		ps[i] = Product{
			ID: i + 1, Name: fmt.Sprintf("%s no. %d", k, i+1), Category: k,
			Price: 5 + float64(i*37%900)/10, Rating: 1 + float64(i*13%40)/10,
			Sold: i * 7919 % 5000, Tags: []string{k, "home", fmt.Sprintf("batch-%d", i%50)},
		}
	}
	b, _ := json.Marshal(ps)
	return b
}()

// listing decodes the catalogue, ranks it and renders the top 50.
func listing() ([]byte, error) {
	var ps []Product
	if err := json.Unmarshal(catalogue, &ps); err != nil {
		return nil, err
	}
	for i := range ps {
		p := &ps[i]
		p.Score = p.Rating*math.Log1p(float64(p.Sold)) - math.Sqrt(p.Price)/4
	}
	sort.Slice(ps, func(a, b int) bool { return ps[a].Score > ps[b].Score })
	return json.Marshal(ps[:50])
}

// redis is a minimal client: a pool of connections, one command at a time.
type redis struct {
	addr string
	pool chan *conn
}

type conn struct {
	net.Conn
	r *bufio.Reader
}

func (r *redis) do(args ...string) (string, bool, error) {
	var c *conn
	select {
	case c = <-r.pool:
	default:
		n, err := net.DialTimeout("tcp", r.addr, 2*time.Second)
		if err != nil {
			return "", false, err
		}
		c = &conn{n, bufio.NewReader(n)}
	}
	v, ok, err := c.do(args)
	if err != nil {
		c.Close()
		return "", false, err
	}
	select {
	case r.pool <- c:
	default:
		c.Close()
	}
	return v, ok, nil
}

func (c *conn) do(args []string) (string, bool, error) {
	var b strings.Builder
	fmt.Fprintf(&b, "*%d\r\n", len(args))
	for _, a := range args {
		fmt.Fprintf(&b, "$%d\r\n%s\r\n", len(a), a)
	}
	c.SetDeadline(time.Now().Add(2 * time.Second))
	if _, err := io.WriteString(c, b.String()); err != nil {
		return "", false, err
	}
	line, err := c.r.ReadString('\n')
	if err != nil {
		return "", false, err
	}
	line = strings.TrimRight(line, "\r\n")
	switch line[0] {
	case '$':
		n, _ := strconv.Atoi(line[1:])
		if n < 0 {
			return "", false, nil
		}
		buf := make([]byte, n+2)
		if _, err := io.ReadFull(c.r, buf); err != nil {
			return "", false, err
		}
		return string(buf[:n]), true, nil
	case '-':
		return "", false, fmt.Errorf("redis: %s", line[1:])
	}
	return line[1:], true, nil
}

func main() {
	log.SetFlags(log.Ltime)
	db := &redis{addr: os.Getenv("REDIS"), pool: make(chan *conn, 32)}
	if len(os.Args) > 1 && os.Args[1] == "worker" {
		worker(db)
	}

	cached := os.Getenv("CACHE") == "on"
	log.Printf("listening on :8080, cache %v", cached)
	http.HandleFunc("/healthz", func(w http.ResponseWriter, _ *http.Request) { io.WriteString(w, "ok\n") })
	http.HandleFunc("/api/products", func(w http.ResponseWriter, _ *http.Request) {
		if _, _, err := db.do("INCR", "views"); err != nil {
			log.Printf("counting the view: %v", err)
		}
		w.Header().Set("Content-Type", "application/json")
		if cached {
			if v, ok, err := db.do("GET", "listing"); err == nil && ok {
				io.WriteString(w, v)
				return
			}
		}
		body, err := listing()
		if err != nil {
			http.Error(w, err.Error(), http.StatusInternalServerError)
			return
		}
		if cached {
			db.do("SET", "listing", string(body), "EX", "60")
		}
		w.Write(body)
	})
	log.Fatal(http.ListenAndServe(":8080", nil))
}

func worker(db *redis) {
	log.Print("refreshing stock levels every 2s")
	for n := 0; ; n++ {
		for id := 1; id <= 200; id++ {
			if _, _, err := db.do("SET", fmt.Sprintf("stock:%d", id), strconv.Itoa((id*31+n)%100)); err != nil {
				log.Printf("stock: %v", err)
				break
			}
		}
		time.Sleep(2 * time.Second)
	}
}
